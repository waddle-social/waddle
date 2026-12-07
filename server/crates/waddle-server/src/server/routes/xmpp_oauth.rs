//! XMPP OAuth routes (XEP-0493) backed by the auth broker.

use super::auth::{AuthHandshakeStore, AuthState, ErrorResponse, PendingFlow};
use super::auth_telemetry::{record_auth_failure, record_auth_success, AuthFailure};
use crate::auth::oauth_grants::OAuthGrantStore;
use crate::auth::redirect::{PkceS256Challenge, RedirectError, XmppClientRedirectUri};
use crate::server::tenant_routing::ResolvedTenant;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tracing::{debug, instrument, warn};
use waddle_xmpp::telemetry::attributes::AuthStage;
use waddle_xmpp::xep::xep0493::{parse_scope_request, scope_value, OAuthScope, DISCOVERY_PATH};

pub fn router(auth_state: Arc<AuthState>) -> Router {
    Router::new()
        .route(DISCOVERY_PATH, get(oauth_discovery_handler))
        .route("/api/auth/xmpp/authorize", get(xmpp_authorize_handler))
        .route("/api/auth/xmpp/token", post(xmpp_token_handler))
        .with_state(auth_state)
}

#[derive(Debug, Serialize)]
struct OAuthServerMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    response_types_supported: Vec<String>,
    grant_types_supported: Vec<String>,
    code_challenge_methods_supported: Vec<String>,
    scopes_supported: Vec<String>,
    token_endpoint_auth_methods_supported: Vec<String>,
}

#[instrument(skip(state))]
pub async fn oauth_discovery_handler(
    State(state): State<Arc<AuthState>>,
    resolved: Option<Extension<ResolvedTenant>>,
) -> Response {
    // A multi-tenant request no tenant was resolved for is refused rather
    // than described by the default tenant's origin.
    let tenant = match state.tenant_or_fallback(resolved) {
        Ok(tenant) => tenant,
        Err(error) => return error.into_response(),
    };
    let base_url = tenant.base_url_str();
    let metadata = OAuthServerMetadata {
        issuer: base_url.clone(),
        authorization_endpoint: format!("{base_url}/api/auth/xmpp/authorize"),
        token_endpoint: format!("{base_url}/api/auth/xmpp/token"),
        response_types_supported: vec!["code".to_string()],
        grant_types_supported: vec!["authorization_code".to_string()],
        code_challenge_methods_supported: vec!["S256".to_string()],
        scopes_supported: OAuthScope::SUPPORTED
            .iter()
            .map(|scope| scope.as_str().to_string())
            .collect(),
        token_endpoint_auth_methods_supported: vec!["none".to_string()],
    };

    (StatusCode::OK, Json(metadata)).into_response()
}

#[derive(Debug, Deserialize)]
pub struct XmppAuthorizeQuery {
    #[serde(default)]
    pub provider: Option<String>,
    pub redirect_uri: String,
    #[serde(default = "default_response_type")]
    pub response_type: String,
    #[serde(default)]
    pub code_challenge: Option<String>,
    #[serde(default)]
    pub code_challenge_method: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    /// Space-delimited scopes (RFC 6749 §3.3). Defaults to
    /// `xmpp:client:normal`, the scope XEP-0493 requires servers to support.
    #[serde(default)]
    pub scope: Option<String>,
}

fn default_response_type() -> String {
    "code".to_string()
}

#[instrument(skip(state, params))]
pub async fn xmpp_authorize_handler(
    State(state): State<Arc<AuthState>>,
    resolved: Option<Extension<ResolvedTenant>>,
    Query(params): Query<XmppAuthorizeQuery>,
) -> impl IntoResponse {
    if params.response_type != "code" {
        record_auth_failure("unknown", None, AuthFailure::AuthorizationMalformed);
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "unsupported_response_type",
                "Only response_type=code is supported",
            )),
        )
            .into_response();
    }

    // RFC 6749 §4.1.2.1: an invalid redirect URI is reported to the user
    // agent, never redirected to.
    let redirect = match XmppClientRedirectUri::parse(&params.redirect_uri) {
        Ok(redirect) => redirect,
        Err(err) => return invalid_authorization_request(&err),
    };
    // XEP-0493 makes PKCE mandatory, and without RFC 7591 client
    // registration it is the only binding between this request and the
    // later token request.
    let code_challenge = match PkceS256Challenge::from_request(
        params.code_challenge.as_deref(),
        params.code_challenge_method.as_deref(),
    ) {
        Ok(challenge) => challenge,
        Err(err) => return invalid_authorization_request(&err),
    };

    // RFC 6749 §4.1.2.1: with a valid redirect URI, an unsupported scope is
    // reported to the client by redirecting to it.
    let scopes = match parse_scope_request(params.scope.as_deref()) {
        Ok(scopes) => scopes,
        Err(_) => {
            record_auth_failure("unknown", None, AuthFailure::AuthorizationMalformed);
            return Redirect::temporary(
                redirect
                    .with_error("invalid_scope", params.state.as_deref())
                    .as_str(),
            )
            .into_response();
        }
    };

    let tenant = match state.tenant_or_fallback(resolved) {
        Ok(tenant) => tenant,
        Err(error) => return error.into_response(),
    };
    let providers = state.providers_for(&tenant);
    let provider_id = match params.provider {
        Some(v) => v,
        None => {
            let list = providers.list();
            if let Some(default) = list.first() {
                default.id.clone()
            } else {
                record_auth_failure("unknown", None, AuthFailure::AuthorizationInvalidClient);
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorResponse::new(
                        "invalid_provider",
                        "No auth providers configured",
                    )),
                )
                    .into_response();
            }
        }
    };

    let provider = match providers.get(&provider_id) {
        Some(v) => v,
        None => {
            record_auth_failure("unknown", None, AuthFailure::AuthorizationInvalidClient);
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new("invalid_provider", "Unknown provider")),
            )
                .into_response();
        }
    };

    match state
        .start_authorization(
            provider,
            PendingFlow::Xmpp {
                client_redirect_uri: redirect.as_str().to_string(),
                client_state: params.state,
                client_code_challenge: Some(code_challenge.as_str().to_string()),
                scopes,
            },
            &tenant,
        )
        .await
    {
        Ok(url) => {
            record_auth_success(AuthStage::OidcAuthorization);
            Redirect::temporary(&url).into_response()
        }
        Err(err) => {
            record_auth_failure(
                &provider.id,
                None,
                AuthFailure::from_error(AuthStage::OidcAuthorization, &err),
            );
            (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse::new("authorization_failed", &err.to_string())),
            )
                .into_response()
        }
    }
}

fn invalid_authorization_request(err: &RedirectError) -> axum::response::Response {
    record_auth_failure("unknown", None, AuthFailure::AuthorizationMalformed);
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse::new("invalid_request", &err.to_string())),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct XmppTokenRequest {
    pub grant_type: String,
    pub code: String,
    pub redirect_uri: String,
    #[serde(default)]
    pub code_verifier: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct XmppTokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: u32,
    pub scope: String,
}

fn pkce_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

#[instrument(skip(state, request))]
pub async fn xmpp_token_handler(
    State(state): State<Arc<AuthState>>,
    resolved: Option<Extension<ResolvedTenant>>,
    Form(request): Form<XmppTokenRequest>,
) -> impl IntoResponse {
    if request.grant_type != "authorization_code" {
        record_auth_failure("waddle", None, AuthFailure::TokenMalformed);
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "unsupported_grant_type",
                "Only authorization_code grant is supported",
            )),
        )
            .into_response();
    }

    // The code, the session it names and the grant recorded for it are the
    // tenant's own (ADR-0022): the tenant is resolved first, and the code is
    // redeemed on the tenant's database only.
    let tenant = match state.tenant_or_fallback(resolved) {
        Ok(tenant) => tenant,
        Err(error) => return error.into_response(),
    };
    let account_db = match state.account_db(&tenant) {
        Ok(db) => db,
        Err(error) => return error.into_response(),
    };
    let sessions = state.sessions_on(&account_db);
    let code = match AuthHandshakeStore::new(account_db.global_actor().clone())
        .take_xmpp_code(&request.code)
        .await
    {
        Ok(Some(code)) => code,
        Ok(None) => {
            record_auth_failure("waddle", None, AuthFailure::TokenInvalidCode);
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(
                    "invalid_grant",
                    "Invalid or expired code",
                )),
            )
                .into_response();
        }
        Err(err) => {
            record_auth_failure(
                "waddle",
                None,
                AuthFailure::from_error(AuthStage::TokenExchange, &err),
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new("server_error", &err.to_string())),
            )
                .into_response();
        }
    };

    if code.is_expired() {
        record_auth_failure("waddle", None, AuthFailure::TokenExpired);
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_grant",
                "Authorization code expired",
            )),
        )
            .into_response();
    }

    if code.redirect_uri != request.redirect_uri {
        record_auth_failure("waddle", None, AuthFailure::TokenInvalidGrant);
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new("invalid_grant", "redirect_uri mismatch")),
        )
            .into_response();
    }

    // Codes are only minted with a challenge; one without is refused rather
    // than exchanged unbound.
    let Some(challenge) = code.code_challenge.as_deref() else {
        record_auth_failure("waddle", None, AuthFailure::TokenInvalidGrant);
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_grant",
                "authorization code has no PKCE challenge",
            )),
        )
            .into_response();
    };
    let Some(verifier) = request.code_verifier.as_deref() else {
        record_auth_failure("waddle", None, AuthFailure::TokenMalformed);
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_request",
                "code_verifier is required",
            )),
        )
            .into_response();
    };

    if pkce_s256(verifier) != challenge {
        record_auth_failure("waddle", None, AuthFailure::TokenInvalidGrant);
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_grant",
                "PKCE verification failed",
            )),
        )
            .into_response();
    }
    let session = match sessions.get_session(&code.session_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            record_auth_failure("waddle", None, AuthFailure::TokenInvalidGrant);
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new("invalid_grant", "Session not found")),
            )
                .into_response();
        }
        Err(err) => {
            record_auth_failure(
                "waddle",
                None,
                AuthFailure::from_error(AuthStage::TokenExchange, &err),
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new("server_error", &err.to_string())),
            )
                .into_response();
        }
    };

    if !state.session_matches_tenant(&tenant, &session.user_jid) {
        record_auth_failure("waddle", None, AuthFailure::TokenInvalidGrant);
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse::new(
                "access_denied",
                "Session does not belong to this tenant domain",
            )),
        )
            .into_response();
    }

    // The owner can list and revoke this authorization (XEP-0494) through
    // the grant recorded here.
    if let Err(err) = OAuthGrantStore::new(&sessions)
        .create(&session.id, &session.user_jid, &code.scopes)
        .await
    {
        warn!(error = %err, "Failed to record XMPP OAuth grant");
        record_auth_failure(
            "waddle",
            None,
            AuthFailure::from_error(AuthStage::TokenExchange, &err),
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new(
                "server_error",
                "Could not record the authorization",
            )),
        )
            .into_response();
    }

    debug!(
        user_jid = %session.user_jid,
        username = %session.username,
        "Issued XMPP OAuth bearer token"
    );
    record_auth_success(AuthStage::TokenExchange);

    (
        StatusCode::OK,
        Json(XmppTokenResponse {
            access_token: session.id,
            token_type: "Bearer".to_string(),
            expires_in: 3600,
            scope: scope_value(&code.scopes),
        }),
    )
        .into_response()
}
