use crate::auth::redirect::TrustedWebOrigins;
use crate::db::DatabasePool;
use crate::profile::ProfileSource;
use crate::server::caps_resolution::ServerDomainJid;
use crate::server::tenant_admins::TenantAdmins;
use crate::server::tenant_routing::TenantHostError;
use std::sync::OnceLock;
use waddle_broker_core::identity::TenantId;

use super::{
    header, oidc, ActorRef, AppState, Arc, AuthError, AuthHandshakeStore, AuthProviderConfig,
    AuthProviderKind, AuthProviderTokenEndpointAuthMethod, BootstrapMembershipConfig, DashMap,
    Digest, Engine, Extension, IdentityService, Mutex, PendingAuthorization, PendingFlow,
    PermissionActor, ProviderRegistry, ResolvedTenant, ServerConfig, SessionManager, Sha256,
    TenantHostResolver, Utc, URL_SAFE_NO_PAD,
};

/// Typed callback the OIDC callback handler fires after a successful
/// login to materialize a conformant PEP avatar + vCard set. The hook
/// implementation registers the publish chain with the
/// `profile_publish_tracker` (`tokio_util::task::TaskTracker`)
/// internally so login latency is unaffected AND the
/// graceful-shutdown drain can `wait()` on in-flight publishes
/// before tearing down the runtime.
pub type ProfilePublishHook = Arc<dyn Fn(jid::BareJid, ProfileSource) + Send + Sync + 'static>;

/// Shared auth state.
///
/// Accounts and their sign-in state live on the database of the tenant that
/// owns them (ADR-0022): `users`, `native_users`, `auth_identities`, the
/// HTTP/OIDC `sessions`, and the OIDC/OAuth handshake rows (`pending_auth`,
/// `device_auth`, `xmpp_auth_codes`, `xmpp_oauth_grants`). An HTTP or OIDC
/// session is therefore per tenant too: it is minted, read and ended on the
/// database of the tenant the request resolved to, and a session cookie of
/// one tenant names no row on another's. The stores are built per call from
/// the tenant's current runtime ([`Self::sessions`], [`Self::identities`],
/// [`Self::handshake`]), never cached, since a reload rebuilds runtimes.
pub struct AuthState {
    /// Keys the session token hashes of every tenant's session store.
    session_hash_key: Option<Vec<u8>>,
    /// Providers from `WADDLE_AUTH_PROVIDERS_JSON`. Used only in
    /// single-tenant mode; multi-tenant requests resolve providers from
    /// their tenant manifest via [`Self::providers_for`].
    pub single_tenant_providers: Arc<ProviderRegistry>,
    pub base_url: String,
    /// Trusted public RFC 7395 endpoint advertised to XMPP clients. Kept
    /// separate from `base_url`, which describes the HTTP application and may
    /// have a different external scheme/authority behind a TLS terminator.
    pub public_xmpp_websocket_url: url::Url,
    pub xmpp_domain: String,
    /// Pre-parsed XMPP domain JID for server-issued IQ stanzas
    /// (e.g. XEP-0115 caps disco#info queries). Validated at startup
    /// so downstream construction sites cannot panic on a malformed
    /// `WADDLE_XMPP_DOMAIN` value at runtime.
    pub caps_server_domain: ServerDomainJid,
    pub http_client: reqwest::Client,
    pub dynamic_oidc_clients: Arc<DashMap<String, oidc::DynamicClientRegistration>>,
    pub dynamic_oidc_client_locks: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// The deployment's application state, from which a request's tenant
    /// reaches its own runtime ([`Self::permission_actor_for`]).
    app_state: Arc<AppState>,
    pub tenant_resolver: Arc<TenantHostResolver>,
    /// Set once at startup after `WebSocketState` exists. The callback
    /// handler reads it via `profile_publish_hook()` and spawns it on
    /// every successful OIDC login.
    profile_publish_hook: OnceLock<ProfilePublishHook>,
}

impl AuthState {
    pub fn new(
        app_state: Arc<AppState>,
        server_config: &ServerConfig,
        public_xmpp_websocket_url: &url::Url,
        encryption_key: Option<&[u8]>,
    ) -> Self {
        let single_tenant_providers = Arc::new(
            ProviderRegistry::try_new(server_config.auth.providers.clone())
                .unwrap_or_else(|e| panic!("invalid provider config at startup: {}", e)),
        );

        let xmpp_domain =
            std::env::var("WADDLE_XMPP_DOMAIN").unwrap_or_else(|_| "localhost".to_string());
        let caps_server_domain = ServerDomainJid::parse(&xmpp_domain).unwrap_or_else(|error| {
            panic!("WADDLE_XMPP_DOMAIN={xmpp_domain:?} is not a valid JID at startup: {error}")
        });
        let base_url = server_config.base_url.trim_end_matches('/').to_string();
        let tenant_resolver = if app_state.tenant_resolver.is_multi_tenant() {
            app_state.tenant_resolver.clone()
        } else {
            let domain_part: jid::DomainPart = xmpp_domain
                .parse()
                .unwrap_or_else(|_| "localhost".parse().expect("valid localhost domain"));
            let muc_domain: jid::DomainPart = format!("muc.{}", domain_part.as_str())
                .parse()
                .unwrap_or_else(|_| "muc.localhost".parse().expect("valid muc domain"));
            let spaces_jid: jid::BareJid = format!("spaces.{}", domain_part.as_str())
                .parse()
                .unwrap_or_else(|_| "spaces.localhost".parse().expect("valid spaces jid"));
            let tenant_id = waddle_broker_core::identity::TenantId::parse(domain_part.as_str())
                .unwrap_or_else(|_| app_state.tenant_resolver.fallback_tenant().tenant_id);
            // `WADDLE_SERVER_ADMINS` is validated when the server starts; an
            // entry outside the account domain here names no administrator.
            let admins = TenantAdmins::from_env(&domain_part).unwrap_or_else(|error| {
                tracing::warn!(%error, "ignoring server-admin configuration that is not valid");
                TenantAdmins::none(&domain_part)
            });
            match ResolvedTenant::from_static_defaults(
                tenant_id,
                &base_url,
                public_xmpp_websocket_url,
                domain_part,
                muc_domain,
                spaces_jid,
                admins,
            ) {
                Ok(fallback) => Arc::new(TenantHostResolver::single_tenant_trusting(
                    fallback.with_gif_proxy_origin(server_config.gif_proxy_origin.clone()),
                    &server_config.trusted_web_origins,
                )),
                Err(_) => app_state.tenant_resolver.clone(),
            }
        };
        Self {
            session_hash_key: encryption_key.map(<[u8]>::to_vec),
            single_tenant_providers,
            base_url,
            public_xmpp_websocket_url: public_xmpp_websocket_url.clone(),
            xmpp_domain,
            caps_server_domain,
            http_client: reqwest::Client::new(),
            dynamic_oidc_clients: Arc::new(DashMap::new()),
            dynamic_oidc_client_locks: Arc::new(DashMap::new()),
            app_state: Arc::clone(&app_state),
            tenant_resolver,
            profile_publish_hook: OnceLock::new(),
        }
    }

    /// The database holding the accounts and sign-in state of `tenant`: its
    /// runtime's. A tenant with no runtime has none, except the deployment's
    /// default tenant, whose accounts are on the deployment database; any
    /// other fails closed rather than reach another tenant's accounts.
    pub fn account_db(
        &self,
        tenant: &ResolvedTenant,
    ) -> Result<Arc<DatabasePool>, TenantHostError> {
        if let Some(runtime) = self.app_state.tenant_runtime(&tenant.tenant_id) {
            return Ok(Arc::clone(&runtime.db));
        }
        if self
            .tenant_resolver
            .tenant_key(tenant)
            .is_deployment_default()
        {
            return Ok(Arc::clone(&self.app_state.db_pool));
        }
        Err(TenantHostError::InternalUnavailable)
    }

    /// The HTTP/OIDC session store of `tenant` (see [`Self::account_db`]).
    pub fn sessions(&self, tenant: &ResolvedTenant) -> Result<SessionManager, TenantHostError> {
        let db = self.account_db(tenant)?;
        Ok(self.sessions_on(&db))
    }

    /// The session store on `db`, for a caller that already resolved the
    /// database of the account's tenant.
    pub fn sessions_on(&self, db: &DatabasePool) -> SessionManager {
        SessionManager::new(db.global_actor().clone(), self.session_hash_key.as_deref())
    }

    /// The external-identity store of `tenant` (see [`Self::account_db`]).
    pub fn identities(&self, tenant: &ResolvedTenant) -> Result<IdentityService, TenantHostError> {
        Ok(IdentityService::new(
            self.account_db(tenant)?.global_actor().clone(),
        ))
    }

    /// The durable OIDC/OAuth handshake rows (`pending_auth`, `device_auth`,
    /// `xmpp_auth_codes`) of `tenant` (see [`Self::account_db`]). They are
    /// durable, never process memory: the pod that mints a state or code is
    /// not necessarily the one that redeems it (#1336). A handshake begun on
    /// one tenant is redeemed only on that tenant.
    pub fn handshake(
        &self,
        tenant: &ResolvedTenant,
    ) -> Result<AuthHandshakeStore, TenantHostError> {
        Ok(AuthHandshakeStore::new(
            self.account_db(tenant)?.global_actor().clone(),
        ))
    }

    /// Each served tenant's account database, one entry per distinct
    /// database (tenants still on the deployment's share one, keyed by the
    /// least of their ids), sorted by tenant. Never empty: with no runtime
    /// bound it is the deployment database under the default tenant. For
    /// work with no tenant of its own: janitors, inventories, startup passes.
    pub fn served_account_dbs(&self) -> Vec<(TenantId, Arc<DatabasePool>)> {
        self.app_state.served_account_dbs()
    }

    /// The permission actor of `tenant`'s runtime: the tenant is the
    /// request's resolved one, never request data.
    pub fn permission_actor_for(
        &self,
        tenant: &ResolvedTenant,
    ) -> Option<ActorRef<PermissionActor>> {
        self.app_state
            .tenant_runtime(&tenant.tenant_id)
            .map(|runtime| runtime.permission_actor.clone())
    }

    /// Resolve the request's tenant from the middleware extension. A
    /// single-tenant deployment falls back to its static configuration (used by
    /// direct unit tests that call auth routers without the outer host-routing
    /// middleware); a multi-tenant one fails closed, since guessing the default
    /// tenant would act on another tenant's accounts.
    pub fn tenant_or_fallback(
        &self,
        ext: Option<Extension<ResolvedTenant>>,
    ) -> Result<ResolvedTenant, TenantHostError> {
        match ext {
            Some(Extension(tenant)) => Ok(tenant),
            None if self.tenant_resolver.is_multi_tenant() => {
                Err(TenantHostError::TenantUnresolved)
            }
            None => Ok(self.tenant_resolver.fallback_tenant()),
        }
    }

    /// The deployment membership configuration for accounts of `tenant`: its
    /// administrators are the tenant's own manifest `admins` (for the default
    /// tenant of a manifest-less deployment, `WADDLE_SERVER_ADMINS`), so an
    /// administrator of one tenant is never an owner of another.
    pub(crate) fn membership_config_for(
        &self,
        tenant: &ResolvedTenant,
    ) -> BootstrapMembershipConfig {
        let admins = if self
            .tenant_resolver
            .tenant_key(tenant)
            .is_deployment_default()
        {
            self.tenant_resolver.default_tenant().admins
        } else {
            tenant.admins.clone()
        };
        BootstrapMembershipConfig::for_admins(admins)
    }

    /// Where a browser sign-in on `tenant` may return to: the tenant's own
    /// origin and its `corsOrigins`, never another tenant's.
    pub fn trusted_web_origins_for(&self, tenant: &ResolvedTenant) -> TrustedWebOrigins {
        TrustedWebOrigins::tenant_only(&tenant.public_base_url, &tenant.cors_origins)
    }

    /// Sign-in providers for `tenant`. In multi-tenant mode these come only
    /// from the tenant's manifest (none declared means sign-in is disabled);
    /// in single-tenant mode they come from `WADDLE_AUTH_PROVIDERS_JSON`.
    pub fn providers_for(&self, tenant: &ResolvedTenant) -> Arc<ProviderRegistry> {
        if !self.tenant_resolver.is_multi_tenant() {
            return Arc::clone(&self.single_tenant_providers);
        }
        self.tenant_resolver
            .snapshot()
            .ok()
            .and_then(|table| table.auth_providers(&tenant.tenant_id))
            .unwrap_or_default()
    }

    /// Returns `true` when `user_jid` belongs to `tenant` in multi-tenant mode
    /// (enforcing strict cross-tenant credential isolation), or unconditionally
    /// in single-tenant mode where only one deployment exists.
    pub(crate) fn session_matches_tenant(&self, tenant: &ResolvedTenant, user_jid: &str) -> bool {
        !self.tenant_resolver.is_multi_tenant() || tenant.owns_jid_str(user_jid)
    }

    /// Install the profile-publish hook. Idempotent (subsequent calls
    /// are no-ops). Called at HTTP bootstrap once `WebSocketState` and
    /// its `pubsub_storage` deps exist.
    pub fn install_profile_publish_hook(&self, hook: ProfilePublishHook) {
        let _ = self.profile_publish_hook.set(hook);
    }

    pub fn profile_publish_hook(&self) -> Option<&ProfilePublishHook> {
        self.profile_publish_hook.get()
    }

    async fn resolve_dynamic_oidc_registration(
        &self,
        provider: &AuthProviderConfig,
        discovery: &oidc::OidcDiscovery,
        redirect_uri: &str,
    ) -> Result<oidc::DynamicClientRegistration, AuthError> {
        // Keyed by issuer too: a manifest reload may point the same provider
        // id at a different issuer, whose clients are not interchangeable.
        let cache_key = format!(
            "{}\0{}\0{}",
            provider.id,
            provider.issuer.as_deref().unwrap_or_default(),
            redirect_uri
        );
        if let Some(cached) = self.dynamic_oidc_clients.get(&cache_key) {
            return Ok(cached.clone());
        }

        let lock = self
            .dynamic_oidc_client_locks
            .entry(cache_key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;

        if let Some(cached) = self.dynamic_oidc_clients.get(&cache_key) {
            return Ok(cached.clone());
        }

        let registered =
            oidc::register_dynamic_client(&self.http_client, provider, discovery, redirect_uri)
                .await?;
        self.dynamic_oidc_clients
            .insert(cache_key, registered.clone());
        Ok(registered)
    }

    #[cfg(test)]
    pub(super) fn session_cookie_header(&self, session_id: Option<&str>, max_age: i64) -> String {
        let tenant = self.tenant_resolver.fallback_tenant();
        self.session_cookie_header_for_tenant(&tenant, session_id, max_age)
    }

    pub(super) fn session_cookie_header_for_tenant(
        &self,
        tenant: &ResolvedTenant,
        session_id: Option<&str>,
        max_age: i64,
    ) -> String {
        let mut parts = vec![
            format!("waddle_session={}", session_id.unwrap_or_default()),
            "Path=/".to_string(),
            "HttpOnly".to_string(),
            "SameSite=Lax".to_string(),
            format!("Max-Age={max_age}"),
        ];

        if tenant.is_https() {
            parts.push("Secure".to_string());
        }

        parts.join("; ")
    }

    fn create_pkce_verifier() -> String {
        use rand::RngExt;
        let bytes: [u8; 32] = rand::rng().random();
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn pkce_challenge(verifier: &str) -> String {
        let digest = Sha256::digest(verifier.as_bytes());
        URL_SAFE_NO_PAD.encode(digest)
    }

    fn random_state() -> String {
        use rand::RngExt;
        let bytes: [u8; 24] = rand::rng().random();
        URL_SAFE_NO_PAD.encode(bytes)
    }

    pub async fn start_authorization(
        &self,
        provider: &AuthProviderConfig,
        flow: PendingFlow,
        tenant: &ResolvedTenant,
    ) -> Result<String, AuthError> {
        let state = Self::random_state();
        let nonce = Self::random_state();
        let code_verifier = Self::create_pkce_verifier();
        let code_challenge = Self::pkce_challenge(&code_verifier);
        let redirect_uri = tenant.callback_url();
        let mut client_id = provider.client_id.clone();
        let mut client_secret = provider.client_secret.clone();
        let mut token_endpoint_auth_method = provider.token_endpoint_auth_method;

        let oidc_discovery = match provider.kind {
            AuthProviderKind::Oidc => Some(
                oidc::discover(
                    &self.http_client,
                    provider.issuer.as_deref().ok_or_else(|| {
                        AuthError::InvalidRequest("oidc provider missing issuer".to_string())
                    })?,
                )
                .await?,
            ),
            AuthProviderKind::OAuth2 => None,
        };

        let authorization_endpoint = match provider.kind {
            AuthProviderKind::Oidc => {
                provider.authorization_endpoint.clone().unwrap_or_else(|| {
                    oidc_discovery
                        .as_ref()
                        .expect("oidc discovery exists for oidc providers")
                        .authorization_endpoint
                        .clone()
                })
            }
            AuthProviderKind::OAuth2 => {
                provider.authorization_endpoint.clone().ok_or_else(|| {
                    AuthError::InvalidRequest(
                        "oauth2 provider missing authorization_endpoint".to_string(),
                    )
                })?
            }
        };

        if matches!(provider.kind, AuthProviderKind::Oidc) && provider.dynamic_client_registration {
            let discovery = oidc_discovery.as_ref().ok_or_else(|| {
                AuthError::InvalidRequest("oidc discovery unavailable for provider".to_string())
            })?;
            let registration = self
                .resolve_dynamic_oidc_registration(provider, discovery, &redirect_uri)
                .await?;

            client_id = registration.client_id;
            client_secret = registration.client_secret;
            token_endpoint_auth_method = match registration.token_endpoint_auth_method.as_str() {
                "client_secret_post" => AuthProviderTokenEndpointAuthMethod::ClientSecretPost,
                "none" => AuthProviderTokenEndpointAuthMethod::NoAuthentication,
                other => {
                    return Err(AuthError::InvalidRequest(format!(
                        "unsupported dynamic token_endpoint_auth_method '{}'",
                        other
                    )));
                }
            };
        }

        let mut url = url::Url::parse(&authorization_endpoint).map_err(|e| {
            AuthError::InvalidRequest(format!("invalid authorization endpoint: {}", e))
        })?;

        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("response_type", "code");
            qp.append_pair("client_id", &client_id);
            qp.append_pair("redirect_uri", &redirect_uri);
            qp.append_pair("scope", &provider.scopes_string());
            qp.append_pair("state", &state);
            qp.append_pair("code_challenge", &code_challenge);
            qp.append_pair("code_challenge_method", "S256");
            qp.append_pair("nonce", &nonce);
        }

        self.handshake(tenant)
            .map_err(|error| AuthError::DatabaseError(error.to_string()))?
            .insert_pending(&PendingAuthorization {
                state,
                tenant_id: tenant.tenant_id.clone(),
                provider_id: provider.id.clone(),
                issuer: provider.issuer.clone(),
                nonce,
                code_verifier,
                redirect_uri,
                client_id,
                client_secret,
                token_endpoint_auth_method,
                require_dpop: provider.require_dpop,
                flow,
                created_at: Utc::now(),
            })
            .await?;

        Ok(url.to_string())
    }

    pub(super) fn extract_session_cookie(headers: &axum::http::HeaderMap) -> Option<String> {
        let cookie_header = headers.get(header::COOKIE)?.to_str().ok()?;
        for pair in cookie_header.split(';') {
            let trimmed = pair.trim();
            if let Some(v) = trimmed.strip_prefix("waddle_session=") {
                return Some(v.to_string());
            }
        }
        None
    }
}
