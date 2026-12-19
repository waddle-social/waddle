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
//!             | {"text":"x"} | {"blob":"<base64>"} ],
//!   "tenant": "second.test" }
//! ```
//!
//! `tenant` names another tenant whose database the statement runs on; one
//! this server does not run is answered 400.
//!
//! `query` answers `{"rows": [[<typed value>, ...], ...]}`, each value in
//! the same shape as a param; `execute` answers `{"rowsAffected": n}`. A
//! failing statement answers 400 with the database error, and its
//! transaction is rolled back.
//!
//! The same module also serves `POST /api/test/sweep-unanswered-calls`
//! (`{"nowMs": 1, "batchSize": 128}`), which runs the production
//! unanswered-call scan on every served outbox at the supplied clock and
//! answers `{"succeeded": bool}`. The scan's memory of settled calls lives in
//! the route and is shared by its requests, as one process's janitor shares
//! its own.
//!
//! `POST /api/test/sweep-meeting-rooms` (`{"nowMs": 1}`) runs one pass of
//! the production meeting room sweep over every served tenant at the
//! supplied clock and answers what it did
//! (`{"archived": n, "cancelled": n, "provisioned": n}`). The sweep's memory
//! of events it found missing lives in the route, as one process's janitor
//! keeps its own.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use waddle_broker_core::identity::TenantId;

use crate::db::{Database, Value};
use crate::meeting_rooms::{MeetingSweep, SweepReport};
use crate::notification_outbox::UnansweredCallScan;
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
    scan: Arc<tokio::sync::Mutex<UnansweredCallScan>>,
    meeting_sweep: Arc<tokio::sync::Mutex<MeetingSweep>>,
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
    #[serde(default)]
    tenant: Option<String>,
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
        .route("/api/test/sweep-unanswered-calls", post(sweep_handler))
        .route("/api/test/sweep-meeting-rooms", post(meeting_sweep_handler))
        .with_state(RouteState {
            websocket,
            auth: Arc::new(auth),
            scan: Arc::default(),
            meeting_sweep: Arc::default(),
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

/// The database of the tenant with the id `tenant`.
fn tenant_database(state: &WebSocketState, tenant: &str) -> Result<Database, (StatusCode, String)> {
    let id = TenantId::parse(tenant).map_err(bad_request)?;
    let runtime = state
        .deps
        .app_state
        .tenant_runtime(&id)
        .ok_or_else(|| bad_request(format!("no tenant {tenant}")))?;
    Ok(runtime.db.global().clone())
}

fn authorize(state: &RouteState, headers: &HeaderMap) -> Result<(), (StatusCode, String)> {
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
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SweepRequest {
    now_ms: i64,
    batch_size: usize,
}

#[derive(Debug, Serialize)]
struct SweepResponse {
    succeeded: bool,
}

async fn sweep_handler(
    State(state): State<RouteState>,
    headers: HeaderMap,
    Json(req): Json<SweepRequest>,
) -> Result<Json<SweepResponse>, (StatusCode, String)> {
    authorize(&state, &headers)?;
    let now = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(req.now_ms)
        .ok_or_else(|| bad_request("nowMs is out of range"))?;
    let mut scan = state.scan.lock().await;
    let mut succeeded = true;
    for outbox in crate::server::tenant_outboxes::served_outboxes(&state.websocket) {
        succeeded &= crate::notification_outbox::sweep_unanswered_calls(
            &outbox.notification_outbox,
            outbox.mam_storage.as_ref(),
            state
                .websocket
                .deps
                .protocol
                .notification_settings_projection
                .as_ref(),
            &mut scan,
            now,
            req.batch_size,
        )
        .await;
    }
    Ok(Json(SweepResponse { succeeded }))
}

async fn handler(
    State(state): State<RouteState>,
    headers: HeaderMap,
    Json(req): Json<SqlRequest>,
) -> Result<Json<SqlResponse>, (StatusCode, String)> {
    authorize(&state, &headers)?;

    let params = req
        .params
        .into_iter()
        .map(to_value)
        .collect::<Result<Vec<_>, _>>()?;
    let db = match &req.tenant {
        Some(tenant) => tenant_database(&state.websocket, tenant)?,
        None => default_database(&state.websocket),
    };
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MeetingSweepRequest {
    now_ms: i64,
}

async fn meeting_sweep_handler(
    State(state): State<RouteState>,
    headers: HeaderMap,
    Json(req): Json<MeetingSweepRequest>,
) -> Result<Json<SweepReport>, (StatusCode, String)> {
    authorize(&state, &headers)?;
    let mut sweep = state.meeting_sweep.lock().await;
    Ok(Json(sweep.run(&state.websocket, req.now_ms).await))
}
