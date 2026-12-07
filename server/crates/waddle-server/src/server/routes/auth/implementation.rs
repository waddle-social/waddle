//! Implementation behind the parent module facade.

use super::callback_handler;
use super::oidc;
use super::Arc;
use super::AuthStage;
use super::AuthState;
use super::DbActor;

use super::ResolvedTenant;
use super::Router;
use super::{get, post};
use super::{header, StatusCode};
use super::{instrument, warn};
use super::{localpart_to_jid, AuthError, AuthProviderTokenEndpointAuthMethod};
use super::{record_auth_failure, record_auth_success, AuthFailure};
use super::{row_value, ValueExt};
use super::{DateTime, Duration, Utc};
use super::{DbExecute, DbQueryOne};
use super::{Deserialize, Serialize};
use super::{Extension, Query, State};
use super::{IntoResponse, Json, Redirect, Response};
use waddle_broker_core::identity::TenantId;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAuthorization {
    pub state: String,
    /// Tenant the sign-in started on; the callback must arrive on it.
    pub tenant_id: TenantId,
    pub provider_id: String,
    /// Issuer of the provider at start time. The callback refuses to
    /// finish if a manifest reload has since changed it.
    pub issuer: Option<String>,
    pub nonce: String,
    pub code_verifier: String,
    pub redirect_uri: String,
    pub client_id: String,
    pub client_secret: String,
    pub token_endpoint_auth_method: AuthProviderTokenEndpointAuthMethod,
    pub require_dpop: bool,
    pub flow: PendingFlow,
    pub created_at: DateTime<Utc>,
}

impl PendingAuthorization {
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.created_at + Duration::minutes(10)
    }

    /// Inclusive boundary (`>=`) to match the store's SQL gates
    /// (`expires_at_ms > now` to act, `<= now` to prune), so an entry
    /// can never pass this check yet be rejected by the database.
    pub fn is_expired(&self) -> bool {
        Utc::now() >= self.expires_at()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PendingFlow {
    Browser {
        next: Option<String>,
        session_transport: BrowserSessionTransport,
    },
    Device {
        device_code: String,
    },
    Xmpp {
        client_redirect_uri: String,
        client_state: Option<String>,
        client_code_challenge: Option<String>,
        /// The scopes the client asked for and the owner is approving.
        scopes: Vec<waddle_xmpp::xep::xep0493::OAuthScope>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrowserSessionTransport {
    Cookie,
    Fragment,
}

impl BrowserSessionTransport {
    pub(in crate::server::routes::auth) fn from_query(value: &str) -> Result<Self, AuthError> {
        match value {
            "cookie" => Ok(Self::Cookie),
            "fragment" => Ok(Self::Fragment),
            _ => Err(AuthError::InvalidRequest(
                "session_transport must be cookie|fragment".to_string(),
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceAuthorization {
    pub device_code: String,
    pub user_code: String,
    /// Tenant the device code was issued on; only that tenant may verify
    /// or approve it.
    pub tenant_id: TenantId,
    pub provider_id: String,
    pub expires_at: DateTime<Utc>,
    pub status: DeviceAuthStatus,
    pub session_id: Option<String>,
}

impl DeviceAuthorization {
    /// Inclusive boundary (`>=`) — see `PendingAuthorization::is_expired`.
    pub fn is_expired(&self) -> bool {
        Utc::now() >= self.expires_at
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceAuthStatus {
    Pending,
    InProgress,
    Approved,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XmppAuthCode {
    pub session_id: String,
    pub redirect_uri: String,
    pub code_challenge: Option<String>,
    /// The scopes approved for the token this code is exchanged for.
    pub scopes: Vec<waddle_xmpp::xep::xep0493::OAuthScope>,
    pub created_at: DateTime<Utc>,
}

impl XmppAuthCode {
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.created_at + Duration::minutes(10)
    }

    /// Inclusive boundary (`>=`) — see `PendingAuthorization::is_expired`.
    pub fn is_expired(&self) -> bool {
        Utc::now() >= self.expires_at()
    }
}

pub fn router(auth_state: Arc<AuthState>) -> Router {
    Router::new()
        .route("/api/auth/providers", get(super::list_providers_handler))
        .route("/api/auth/start", get(super::start_handler))
        .route("/api/auth/callback", get(callback_handler))
        .route("/api/auth/session", get(super::session_handler))
        .route("/api/auth/logout", post(super::logout_handler))
        .with_state(auth_state)
}

#[derive(Debug, Deserialize)]
pub struct StartQuery {
    pub provider: String,
    #[serde(default = "default_flow")]
    pub flow: String,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default = "default_session_transport")]
    pub session_transport: String,

    // Device field
    #[serde(default)]
    pub device_code: Option<String>,
}

pub(in crate::server::routes::auth) fn default_flow() -> String {
    "browser".to_string()
}

pub(in crate::server::routes::auth) fn default_session_transport() -> String {
    "cookie".to_string()
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SessionQuery {
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LogoutRequest {
    pub session_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SessionResponse {
    pub session_id: String,
    pub username: String,
    pub avatar_url: Option<String>,
    pub xmpp_localpart: String,
    pub jid: String,
    pub xmpp_websocket_url: String,
    pub link_preview_media_origin: String,
    /// Origin of the web app whose `/api/giphy` proxy serves this tenant's
    /// GIF search; omitted when the tenant names none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gif_proxy_origin: Option<String>,
    pub is_expired: bool,
    pub expires_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
    pub message: String,
}

impl ErrorResponse {
    pub fn new(error: &str, message: &str) -> Self {
        Self {
            error: error.to_string(),
            message: message.to_string(),
        }
    }
}

pub(in crate::server::routes) fn auth_error_to_response(
    err: AuthError,
) -> (StatusCode, Json<ErrorResponse>) {
    let status = match err {
        AuthError::InvalidProvider(_) | AuthError::InvalidRequest(_) | AuthError::InvalidState => {
            StatusCode::BAD_REQUEST
        }
        AuthError::SessionNotFound => StatusCode::NOT_FOUND,
        AuthError::SessionExpired => StatusCode::UNAUTHORIZED,
        // The provider's username is held by another identity, or belonged
        // to a retired account: no account is created under another name.
        AuthError::UserAlreadyExists(_) | AuthError::JidRetired => StatusCode::CONFLICT,
        AuthError::AuthorizationFailed(_)
        | AuthError::TokenExchangeFailed(_)
        | AuthError::UserInfoFailed(_)
        | AuthError::HttpError(_)
        | AuthError::ProviderUnreachable(_)
        | AuthError::JwtError(_) => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };

    let code = match &err {
        AuthError::InvalidProvider(_) => "invalid_provider",
        AuthError::InvalidRequest(_) => "invalid_request",
        AuthError::InvalidState => "invalid_state",
        AuthError::SessionNotFound => "session_not_found",
        AuthError::SessionExpired => "session_expired",
        AuthError::AuthorizationFailed(_) => "authorization_failed",
        AuthError::TokenExchangeFailed(_) => "token_exchange_failed",
        AuthError::UserInfoFailed(_) => "userinfo_failed",
        AuthError::JwtError(_) => "jwt_error",
        AuthError::ProviderUnreachable(_) => "provider_unreachable",
        AuthError::UserAlreadyExists(_) => "username_taken",
        AuthError::JidRetired => "username_retired",
        _ => "auth_error",
    };

    (status, Json(ErrorResponse::new(code, &err.to_string())))
}

pub(in crate::server::routes) fn auth_error_response(
    provider: &str,
    stage: AuthStage,
    err: AuthError,
) -> Response {
    record_auth_failure(provider, None, AuthFailure::from_error(stage, &err));
    match err {
        AuthError::HttpError(detail) => {
            let (code, message) = match stage {
                AuthStage::OidcAuthorization => (
                    "authorization_failed",
                    format!("Authorization failed: {detail}"),
                ),
                AuthStage::OidcCallback => {
                    ("jwt_error", format!("JWT validation failed: {detail}"))
                }
                AuthStage::TokenExchange => (
                    "token_exchange_failed",
                    format!("Token exchange failed: {detail}"),
                ),
                AuthStage::Userinfo => (
                    "userinfo_failed",
                    format!("User info fetch failed: {detail}"),
                ),
                AuthStage::State | AuthStage::DeviceFlow | AuthStage::Scram => {
                    ("auth_error", format!("HTTP request failed: {detail}"))
                }
            };
            (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse::new(code, &message)),
            )
                .into_response()
        }
        other => auth_error_to_response(other).into_response(),
    }
}

pub(in crate::server::routes::auth) async fn load_avatar_url(
    actor: &kameo::actor::ActorRef<DbActor>,
    user_jid: &str,
) -> Result<Option<String>, AuthError> {
    let row = actor
        .ask(DbQueryOne {
            sql: "SELECT u.avatar_url,
                         (
                             SELECT ai.raw_claims_json
                             FROM auth_identities ai
                             WHERE ai.user_jid = u.jid
                             ORDER BY ai.last_login_at DESC
                             LIMIT 1
                         )
                  FROM users u
                  WHERE u.jid = ? LIMIT 1"
                .to_string(),
            params: vec![user_jid.into()],
        })
        .await
        .map_err(|e| AuthError::DatabaseError(format!("Failed to query avatar_url: {}", e)))?;

    match row {
        Some(row) => {
            let avatar_url = row_value(&row, 0)
                .and_then(ValueExt::as_optional_string)
                .map_err(|e| {
                    AuthError::DatabaseError(format!("Failed to get avatar_url: {}", e))
                })?;
            if avatar_url.is_some() {
                return Ok(avatar_url);
            }

            let raw_claims_json = row_value(&row, 1)
                .and_then(ValueExt::as_optional_string)
                .map_err(|e| {
                    AuthError::DatabaseError(format!("Failed to get raw_claims_json: {}", e))
                })?;
            let Some(raw_claims_json) = raw_claims_json else {
                return Ok(None);
            };

            let claims =
                serde_json::from_str::<serde_json::Value>(&raw_claims_json).map_err(|e| {
                    AuthError::DatabaseError(format!("Failed to parse raw_claims_json: {}", e))
                })?;
            let avatar_url = oidc::avatar_url_from_claims(&claims);
            if let Some(ref avatar_url) = avatar_url {
                actor
                    .ask(DbExecute {
                        sql: "UPDATE users SET avatar_url = ?, updated_at = ? WHERE jid = ?"
                            .to_string(),
                        params: vec![
                            avatar_url.clone().into(),
                            Utc::now().to_rfc3339().into(),
                            user_jid.into(),
                        ],
                    })
                    .await
                    .map_err(|e| {
                        AuthError::DatabaseError(format!("Failed to backfill avatar_url: {}", e))
                    })?;
            }
            Ok(avatar_url)
        }
        None => Ok(None),
    }
}

#[instrument(skip(state, tenant))]
pub async fn list_providers_handler(
    State(state): State<Arc<AuthState>>,
    tenant: Option<Extension<ResolvedTenant>>,
) -> impl IntoResponse {
    let tenant = match state.tenant_or_fallback(tenant) {
        Ok(tenant) => tenant,
        Err(error) => return error.into_response(),
    };
    (StatusCode::OK, Json(state.providers_for(&tenant).list())).into_response()
}

#[instrument(skip(state, tenant, query))]
pub async fn start_handler(
    State(state): State<Arc<AuthState>>,
    tenant: Option<Extension<ResolvedTenant>>,
    Query(query): Query<super::StartQuery>,
) -> impl IntoResponse {
    let tenant = match state.tenant_or_fallback(tenant) {
        Ok(tenant) => tenant,
        Err(error) => return error.into_response(),
    };
    let trusted_origins = state.trusted_web_origins_for(&tenant);
    let providers = state.providers_for(&tenant);
    let provider = match providers.get(&query.provider) {
        Some(p) => p,
        None => {
            record_auth_failure("unknown", None, AuthFailure::AuthorizationInvalidClient);
            return auth_error_to_response(AuthError::InvalidProvider(query.provider))
                .into_response();
        }
    };

    let flow = match query.flow.as_str() {
        "browser" => {
            let session_transport =
                match BrowserSessionTransport::from_query(&query.session_transport) {
                    Ok(value) => value,
                    Err(err) => {
                        return auth_error_response(&provider.id, AuthStage::OidcAuthorization, err)
                    }
                };
            // Refuse an untrusted return URL before the provider round
            // trip; the callback checks it again before minting a session.
            if let Err(err) = trusted_origins.resolve_return_url(query.next.as_deref()) {
                record_auth_failure(&provider.id, None, AuthFailure::AuthorizationMalformed);
                return auth_error_to_response(AuthError::InvalidRequest(err.to_string()))
                    .into_response();
            }
            PendingFlow::Browser {
                next: query.next,
                session_transport,
            }
        }
        "device" => {
            let Some(device_code) = query.device_code else {
                record_auth_failure(&provider.id, None, AuthFailure::DeviceMalformed);
                return auth_error_to_response(AuthError::InvalidRequest(
                    "device flow requires device_code".to_string(),
                ))
                .into_response();
            };
            PendingFlow::Device { device_code }
        }
        // XEP-0493 clients start at `/api/auth/xmpp/authorize`, which
        // validates the redirect URI and PKCE challenge.
        _ => {
            return auth_error_response(
                &provider.id,
                AuthStage::OidcAuthorization,
                AuthError::InvalidRequest("flow must be browser|device".to_string()),
            );
        }
    };

    match state.start_authorization(provider, flow, &tenant).await {
        Ok(url) => {
            record_auth_success(AuthStage::OidcAuthorization);
            Redirect::temporary(&url).into_response()
        }
        Err(err) => auth_error_response(&provider.id, AuthStage::OidcAuthorization, err),
    }
}

#[instrument(skip_all)]
pub async fn session_handler(
    State(state): State<Arc<AuthState>>,
    tenant: Option<Extension<ResolvedTenant>>,
    Query(query): Query<super::SessionQuery>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let tenant = match state.tenant_or_fallback(tenant) {
        Ok(tenant) => tenant,
        Err(error) => return error.into_response(),
    };
    let session_id = query
        .session_id
        .or_else(|| AuthState::extract_session_cookie(&headers));

    let Some(session_id) = session_id else {
        return auth_error_to_response(AuthError::SessionNotFound).into_response();
    };
    // A session is the tenant's own: it is read on the tenant's database.
    let sessions = match state.sessions(&tenant) {
        Ok(sessions) => sessions,
        Err(error) => return error.into_response(),
    };

    match sessions.get_session(&session_id).await {
        Ok(Some(session)) => {
            if !state.session_matches_tenant(&tenant, &session.user_jid) {
                return (
                    StatusCode::FORBIDDEN,
                    Json(super::ErrorResponse::new(
                        "tenant_mismatch",
                        "Session does not belong to this tenant",
                    )),
                )
                    .into_response();
            }
            let is_expired = session.is_expired();
            let expires_at = session.expires_at.map(|v| v.to_rfc3339());
            let jid = localpart_to_jid(&session.xmpp_localpart, tenant.xmpp_domain.as_str())
                .unwrap_or_else(|_| session.user_jid.clone());
            let avatar_url = match load_avatar_url(&sessions.actor_ref(), &session.user_jid).await {
                Ok(avatar_url) => avatar_url,
                Err(err) => return auth_error_to_response(err).into_response(),
            };
            (
                StatusCode::OK,
                Json(super::SessionResponse {
                    session_id: session.id,
                    username: session.username,
                    avatar_url,
                    xmpp_localpart: session.xmpp_localpart,
                    jid,
                    xmpp_websocket_url: tenant.public_ws_url.as_str().to_owned(),
                    link_preview_media_origin: tenant.base_url_str(),
                    gif_proxy_origin: tenant
                        .gif_proxy_origin
                        .as_ref()
                        .map(url::Origin::ascii_serialization),
                    is_expired,
                    expires_at,
                }),
            )
                .into_response()
        }
        Ok(None) => auth_error_to_response(AuthError::SessionNotFound).into_response(),
        Err(err) => auth_error_to_response(err).into_response(),
    }
}

#[instrument(skip_all)]
pub async fn logout_handler(
    State(state): State<Arc<AuthState>>,
    tenant: Option<Extension<ResolvedTenant>>,
    headers: axum::http::HeaderMap,
    body: Option<Json<super::LogoutRequest>>,
) -> impl IntoResponse {
    let tenant = match state.tenant_or_fallback(tenant) {
        Ok(tenant) => tenant,
        Err(error) => return error.into_response(),
    };
    let requested = body.and_then(|Json(payload)| payload.session_id);
    let session_id = requested.or_else(|| AuthState::extract_session_cookie(&headers));

    if let Some(session_id) = session_id {
        // A session is the tenant's own: it is ended on the tenant's
        // database.
        let sessions = match state.sessions(&tenant) {
            Ok(sessions) => sessions,
            Err(error) => return error.into_response(),
        };
        match sessions.get_session(&session_id).await {
            Ok(Some(session)) => {
                if !state.session_matches_tenant(&tenant, &session.user_jid) {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(super::ErrorResponse::new(
                            "tenant_mismatch",
                            "Session does not belong to this tenant",
                        )),
                    )
                        .into_response();
                }
                if let Err(err) = sessions.delete_session(&session_id).await {
                    warn!(error = %err, "Failed to delete session on logout");
                }
            }
            Ok(None) => {}
            Err(err) => {
                warn!(error = %err, "Failed to inspect session before logout");
            }
        }
    }

    let mut resp = StatusCode::NO_CONTENT.into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        state
            .session_cookie_header_for_tenant(&tenant, None, 0)
            .parse()
            .expect("valid cookie"),
    );
    resp
}
