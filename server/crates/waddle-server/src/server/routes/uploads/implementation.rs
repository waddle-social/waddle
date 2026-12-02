//! Implementation behind the parent module facade.

use super::download_handler;
use super::AppState;
use super::Arc;
use super::Bytes;
#[cfg(test)]
use super::Database;
use super::IntoResponse;
use super::ResolvedTenant;
use super::Serialize;
use super::{error, info, instrument, warn};
use super::{get, put};
use super::{header, HeaderMap, StatusCode};
use super::{row_value, ValueExt};
use super::{DbActor, DbExecute, DbQueryOne};
use super::{DefaultBodyLimit, Extension, Path, State};
use super::{Json, Router};

pub(in crate::server::routes::uploads) const DEFAULT_MAX_UPLOAD_SIZE: u64 = 10 * 1024 * 1024;
pub(crate) const MAX_DATABASE_UPLOAD_SIZE: u64 = i64::MAX as u64;

/// Extended application state for upload routes.
///
/// File storage is delegated to the `BlobStorage` trait on `AppState`,
/// which may be local filesystem or S3-compatible (e.g. Cloudflare R2).
pub struct UploadState {
    /// Core app state (includes blob storage backend)
    pub app_state: Arc<AppState>,
}

impl UploadState {
    /// Create new upload state
    pub fn new(app_state: Arc<AppState>) -> Self {
        Self { app_state }
    }

    /// Get the global database reference
    #[cfg(test)]
    pub(in crate::server::routes::uploads) fn global_db(&self) -> &Database {
        self.app_state.db_pool.global()
    }

    /// The deployment's database actor, for tests that seed the default
    /// tenant's slots.
    #[cfg(test)]
    pub(in crate::server::routes::uploads) fn global_actor(
        &self,
    ) -> kameo::actor::ActorRef<DbActor> {
        self.app_state.db_pool.global_actor().clone()
    }

    /// The database actor of `tenant`, where its upload slots are. The
    /// tenant is the request's resolved one, never request data.
    pub(in crate::server::routes::uploads) fn tenant_actor(
        &self,
        tenant: &ResolvedTenant,
    ) -> Result<kameo::actor::ActorRef<DbActor>, UploadError> {
        self.app_state
            .tenant_runtime(&tenant.tenant_id)
            .map(|runtime| runtime.db.global_actor().clone())
            .ok_or_else(|| {
                UploadError::Database(format!("no runtime for tenant {}", tenant.tenant_id))
            })
    }
}

pub(crate) fn max_upload_size() -> u64 {
    max_upload_size_from_env_value(std::env::var("WADDLE_MAX_UPLOAD_SIZE").ok().as_deref())
}

pub(crate) fn upload_size_to_i64(size: u64) -> Option<i64> {
    i64::try_from(size).ok()
}

pub(in crate::server::routes::uploads) fn max_upload_size_from_env_value(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.parse::<u64>().ok())
        .map(|size| size.min(MAX_DATABASE_UPLOAD_SIZE))
        .unwrap_or(DEFAULT_MAX_UPLOAD_SIZE)
}

pub(in crate::server::routes::uploads) fn upload_body_limit() -> DefaultBodyLimit {
    // The upload handler extracts the request body as `Bytes`, so Axum's
    // default 2 MiB limit would reject larger uploads before our slot/size
    // validation runs. Keep the HTTP body cap aligned with the XMPP slot cap.
    let limit = usize::try_from(max_upload_size()).unwrap_or(usize::MAX);
    DefaultBodyLimit::max(limit)
}

/// Create the uploads router
pub fn router(upload_state: Arc<UploadState>) -> Router {
    Router::new()
        // Upload endpoint (PUT /api/upload/{slot_id})
        .route(
            "/api/upload/{slot_id}",
            put(super::upload_handler).options(upload_options_handler),
        )
        // Download endpoint (GET /api/files/{slot_id}/{filename})
        .route("/api/files/{slot_id}/{filename}", get(download_handler))
        .layer(upload_body_limit())
        .with_state(upload_state)
}

/// OPTIONS /api/upload/{slot_id}
///
/// Explicit preflight response for XEP-0363 CORS checks.
pub(in crate::server::routes::uploads) async fn upload_options_handler() -> impl IntoResponse {
    (
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (header::ACCESS_CONTROL_ALLOW_METHODS, "PUT, OPTIONS"),
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "Content-Type, Access-Control-Request-Method, Access-Control-Request-Headers, Origin",
            ),
        ],
    )
}

// === Response Types ===

/// Error response
#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
    pub message: String,
}

impl super::ErrorResponse {
    pub(in crate::server::routes::uploads) fn new(error: &str, message: &str) -> Self {
        Self {
            error: error.to_string(),
            message: message.to_string(),
        }
    }
}

/// Upload-specific error type
#[derive(Debug)]
pub enum UploadError {
    /// Slot not found
    SlotNotFound(String),
    /// Slot expired
    SlotExpired(String),
    /// Slot already used
    SlotAlreadyUsed(String),
    /// File size mismatch
    SizeMismatch { expected: i64, actual: i64 },
    /// PUT Content-Type differs from the type declared in the slot request
    ContentTypeMismatch { expected: String, actual: String },
    /// Storage error
    Storage(String),
    /// Database error
    Database(String),
    /// File not found
    FileNotFound(String),
    /// Cross-tenant access denied
    Forbidden(String),
    /// The request carries no resolved tenant in a multi-tenant deployment
    TenantUnresolved,
}

/// Convert UploadError to HTTP response
pub(in crate::server::routes::uploads) fn upload_error_to_response(
    err: UploadError,
) -> (StatusCode, Json<ErrorResponse>) {
    match err {
        UploadError::SlotNotFound(msg) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("slot_not_found", &msg)),
        ),
        UploadError::SlotExpired(msg) => (
            StatusCode::GONE,
            Json(ErrorResponse::new("slot_expired", &msg)),
        ),
        UploadError::SlotAlreadyUsed(msg) => (
            StatusCode::CONFLICT,
            Json(ErrorResponse::new("slot_already_used", &msg)),
        ),
        UploadError::ContentTypeMismatch { expected, actual } => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(ErrorResponse::new(
                "content_type_mismatch",
                &format!(
                    "Content-Type mismatch: slot declared '{}', got '{}'",
                    expected, actual
                ),
            )),
        ),
        UploadError::SizeMismatch { expected, actual } => (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "size_mismatch",
                &format!(
                    "File size mismatch: expected {} bytes, got {} bytes",
                    expected, actual
                ),
            )),
        ),
        UploadError::Storage(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new("storage_error", &msg)),
        ),
        UploadError::Database(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new("database_error", &msg)),
        ),
        UploadError::FileNotFound(msg) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("file_not_found", &msg)),
        ),
        UploadError::Forbidden(msg) => (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse::new("tenant_mismatch", &msg)),
        ),
        UploadError::TenantUnresolved => (
            StatusCode::MISDIRECTED_REQUEST,
            Json(ErrorResponse::new(
                "tenant_unresolved",
                "Request was not resolved to a tenant",
            )),
        ),
    }
}

/// The tenant a request acts for. The tenant middleware attaches it from the
/// `Host`; a request without one is refused in a multi-tenant deployment and
/// is the single tenant's in a single-tenant one.
pub(in crate::server::routes::uploads) fn request_tenant(
    state: &UploadState,
    tenant: Option<Extension<ResolvedTenant>>,
) -> Result<ResolvedTenant, UploadError> {
    match tenant {
        Some(Extension(tenant)) => Ok(tenant),
        None if state.app_state.tenant_resolver.is_multi_tenant() => {
            warn!("Rejecting upload request with no resolved tenant");
            Err(UploadError::TenantUnresolved)
        }
        None => Ok(state.app_state.tenant_resolver.fallback_tenant()),
    }
}

/// Refuse a slot whose requester is not an account of `tenant`.
pub(in crate::server::routes::uploads) fn ensure_slot_owned_by(
    tenant: &ResolvedTenant,
    slot_id: &str,
    slot: &UploadSlotInfo,
) -> Result<(), UploadError> {
    if tenant.owns_jid_str(&slot.requester_jid) {
        return Ok(());
    }
    warn!(
        slot_id = %slot_id,
        tenant = %tenant.tenant_id,
        "Rejecting cross-tenant upload slot access"
    );
    Err(UploadError::Forbidden(
        "Upload slot does not belong to this tenant".to_string(),
    ))
}

/// Blob key of a slot's object, under its owning tenant.
pub(in crate::server::routes::uploads) fn slot_storage_key(
    tenant: &ResolvedTenant,
    slot_id: &str,
    filename: &str,
) -> String {
    format!("{}/{}/{}", tenant.tenant_id, slot_id, filename)
}

/// Upload slot information from database
#[derive(Debug)]
pub(in crate::server::routes::uploads) struct UploadSlotInfo {
    pub(in crate::server::routes::uploads) requester_jid: String,
    pub(in crate::server::routes::uploads) filename: String,
    pub(in crate::server::routes::uploads) size_bytes: i64,
    pub(in crate::server::routes::uploads) content_type: String,
    pub(in crate::server::routes::uploads) status: String,
    pub(in crate::server::routes::uploads) storage_key: Option<String>,
    pub(in crate::server::routes::uploads) expires_at: String,
}

/// Fetch upload slot from database
pub(in crate::server::routes::uploads) async fn get_upload_slot(
    actor: kameo::actor::ActorRef<DbActor>,
    slot_id: &str,
) -> Result<Option<UploadSlotInfo>, String> {
    let query = r#"
        SELECT id, requester_jid, filename, size_bytes, content_type, status, storage_key, expires_at
        FROM upload_slots
        WHERE id = ?
    "#;

    let row = actor
        .ask(DbQueryOne {
            sql: query.to_string(),
            params: vec![slot_id.into()],
        })
        .await
        .map_err(|e| format!("Failed to query upload slot: {}", e))?;

    match row {
        Some(row) => {
            let requester_jid = row_value(&row, 1)
                .and_then(ValueExt::as_string)
                .map_err(|e| format!("Failed to get requester_jid: {}", e))?;
            let filename = row_value(&row, 2)
                .and_then(ValueExt::as_string)
                .map_err(|e| format!("Failed to get filename: {}", e))?;
            let size_bytes =
                match row_value(&row, 3).map_err(|e| format!("Failed to get size_bytes: {}", e))? {
                    crate::db::Value::Integer(value) => *value,
                    other => {
                        return Err(format!(
                            "Failed to get size_bytes: unexpected value {:?}",
                            other
                        ));
                    }
                };
            let content_type = row_value(&row, 4)
                .and_then(ValueExt::as_string)
                .map_err(|e| format!("Failed to get content_type: {}", e))?;
            let status = row_value(&row, 5)
                .and_then(ValueExt::as_string)
                .map_err(|e| format!("Failed to get status: {}", e))?;
            let storage_key = row_value(&row, 6)
                .and_then(ValueExt::as_optional_string)
                .map_err(|e| format!("Failed to get storage_key: {}", e))?;
            let expires_at = row_value(&row, 7)
                .and_then(ValueExt::as_string)
                .map_err(|e| format!("Failed to get expires_at: {}", e))?;

            Ok(Some(UploadSlotInfo {
                requester_jid,
                filename,
                size_bytes,
                content_type,
                status,
                storage_key,
                expires_at,
            }))
        }
        None => Ok(None),
    }
}

/// Update slot status to 'uploaded' and set storage_key
pub(in crate::server::routes::uploads) async fn mark_slot_uploaded(
    actor: kameo::actor::ActorRef<DbActor>,
    slot_id: &str,
    storage_key: &str,
) -> Result<(), String> {
    let now = chrono::Utc::now().to_rfc3339();
    let query = r#"
        UPDATE upload_slots
        SET status = 'uploaded', storage_key = ?, uploaded_at = ?
        WHERE id = ?
    "#;

    actor
        .ask(DbExecute {
            sql: query.to_string(),
            params: vec![storage_key.into(), now.into(), slot_id.into()],
        })
        .await
        .map_err(|e| format!("Failed to update slot status: {}", e))?;

    Ok(())
}

/// Check if slot has expired
pub(in crate::server::routes::uploads) fn is_slot_expired(expires_at: &str) -> bool {
    match chrono::DateTime::parse_from_rfc3339(expires_at) {
        Ok(expiry) => chrono::Utc::now() > expiry,
        Err(_) => {
            // If we can't parse the expiry, treat as expired for safety
            warn!("Failed to parse slot expiry time: {}", expires_at);
            true
        }
    }
}

// === Handlers ===

/// PUT /api/upload/{slot_id}
///
/// Upload a file to a pre-allocated slot. The slot must:
/// - Exist in the database
/// - Have status 'pending'
/// - Not be expired
/// - Match the Content-Length header with expected size
#[instrument(skip(state, tenant, headers, body))]
pub async fn upload_handler(
    State(state): State<Arc<UploadState>>,
    tenant: Option<Extension<ResolvedTenant>>,
    Path(slot_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    info!("Processing upload for slot: {}", slot_id);

    let tenant = match request_tenant(&state, tenant) {
        Ok(tenant) => tenant,
        Err(err) => return upload_error_to_response(err).into_response(),
    };

    // Get upload slot from database
    let actor = match state.tenant_actor(&tenant) {
        Ok(actor) => actor,
        Err(err) => return upload_error_to_response(err).into_response(),
    };
    let slot = match get_upload_slot(actor.clone(), &slot_id).await {
        Ok(Some(slot)) => slot,
        Ok(None) => {
            warn!("Upload slot not found: {}", slot_id);
            return upload_error_to_response(UploadError::SlotNotFound(format!(
                "Upload slot '{}' not found",
                slot_id
            )))
            .into_response();
        }
        Err(err) => {
            error!("Database error fetching slot: {}", err);
            return upload_error_to_response(UploadError::Database(err)).into_response();
        }
    };

    if let Err(err) = ensure_slot_owned_by(&tenant, &slot_id, &slot) {
        return upload_error_to_response(err).into_response();
    }

    // Check slot status
    if slot.status == "uploaded" {
        warn!("Slot already used: {}", slot_id);
        return upload_error_to_response(UploadError::SlotAlreadyUsed(format!(
            "Upload slot '{}' has already been used",
            slot_id
        )))
        .into_response();
    }

    if slot.status != "pending" {
        warn!("Invalid slot status: {} for slot {}", slot.status, slot_id);
        return upload_error_to_response(UploadError::SlotNotFound(format!(
            "Upload slot '{}' is not in pending state",
            slot_id
        )))
        .into_response();
    }

    // Check expiry
    if is_slot_expired(&slot.expires_at) {
        warn!("Slot expired: {}", slot_id);
        return upload_error_to_response(UploadError::SlotExpired(format!(
            "Upload slot '{}' has expired",
            slot_id
        )))
        .into_response();
    }

    // Get actual body size
    let body_size = body.len() as i64;

    // Get Content-Length from headers for validation (if provided)
    if let Some(content_length) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok())
    {
        // Validate Content-Length header matches expected size
        if content_length != slot.size_bytes {
            warn!(
                "Content-Length mismatch for slot {}: expected {}, got {}",
                slot_id, slot.size_bytes, content_length
            );
            return upload_error_to_response(UploadError::SizeMismatch {
                expected: slot.size_bytes,
                actual: content_length,
            })
            .into_response();
        }
    }

    // Validate actual body size matches expected
    if body_size != slot.size_bytes {
        warn!(
            "Size mismatch for slot {}: expected {}, got {}",
            slot_id, slot.size_bytes, body_size
        );
        return upload_error_to_response(UploadError::SizeMismatch {
            expected: slot.size_bytes,
            actual: body_size,
        })
        .into_response();
    }

    // XEP-0363 §5: reject the file if the Content-Type was specified in the
    // slot request and does not match. Slots without a declared type store
    // application/octet-stream, which accepts any PUT Content-Type.
    if let Some(content_type) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        if slot.content_type != "application/octet-stream"
            && !waddle_xmpp::xep::xep0363::content_type_matches(&slot.content_type, content_type)
        {
            warn!(
                "Content-Type mismatch for slot {}: expected '{}', got '{}'",
                slot_id, slot.content_type, content_type
            );
            return upload_error_to_response(UploadError::ContentTypeMismatch {
                expected: slot.content_type.clone(),
                actual: content_type.to_string(),
            })
            .into_response();
        }
    }

    // Store via blob storage backend (local filesystem or S3/R2)
    let storage_key = slot_storage_key(&tenant, &slot_id, &slot.filename);

    if let Err(err) = state
        .app_state
        .blob_storage
        .put(&storage_key, body.clone(), &slot.content_type)
        .await
    {
        error!("Failed to store blob: {}", err);
        return upload_error_to_response(UploadError::Storage(format!(
            "Failed to store file: {}",
            err
        )))
        .into_response();
    }

    // Update slot status in database
    if let Err(err) = mark_slot_uploaded(actor, &slot_id, &storage_key).await {
        error!("Failed to update slot status: {}", err);
        warn!("File uploaded but database status update failed");
    }

    info!(
        "Upload complete: {} bytes stored at {}",
        body_size, storage_key
    );

    StatusCode::CREATED.into_response()
}
