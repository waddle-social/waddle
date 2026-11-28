//! Strict `Host`-derived multi-tenant routing and `/etc/waddle/tenants` hot-reload.
//!
//! In multi-tenant mode (`WADDLE_TENANTS_DIR` configured), every application HTTP
//! and WebSocket request resolves its [`ResolvedTenant`] strictly from the HTTP
//! `Host` header (or HTTP/2 `:authority` when `Host` is absent). `X-Forwarded-Host`
//! and caller-claimed query/body/header tenant identifiers are never consulted.
//!
//! Each tenant manifest is validated on its own. A manifest that is invalid,
//! or that claims a hostname another tenant owns, disables only the tenant it
//! declares; the routing table is still built from the others, at boot and on
//! every reload. Rejections are logged and counted
//! (`xmpp.tenancy.manifest.rejected`).
//!
//! A hostname belongs to exactly one tenant:
//! - the default tenant's own host (from `WADDLE_BASE_URL`) belongs to it;
//! - a hostname equal to a tenant's XMPP domain belongs to that tenant;
//! - otherwise, on reload, a host already served keeps its tenant;
//! - any other hostname claimed by several tenants disables all of them.
//!
//! Operational endpoints (`/health`, `/healthz`, `/ready`, `/readyz`, `/metrics`,
//! `/api/v1/health`, `/.well-known/acme-challenge/*`) stay mounted on the outer
//! operational router so pod-IP kubelet probes, cluster Service scrapes, and ACME
//! HTTP-01 challenges work without a tenant `Host` header.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use jid::{BareJid, DomainPart};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use url::{Origin, Url};
use waddle_broker_core::identity::TenantId;
use waddle_broker_core::permission::{PermissionBackend, TenantAuthzStoreRef};
use waddle_xmpp::identity::CanonicalDomain;
use waddle_xmpp::telemetry::attributes::TenantManifestRejection;

use crate::auth::ProviderRegistry;
use crate::db::tenant_registry::ServerTenantRegistry;
use crate::server::routes::websocket::XmppServiceDomains;
use crate::server::tenancy_bootstrap::{
    hash_tenants_dir, load_tenant_manifests_with_digest, openfga_store_ref,
    report_rejected_manifest_files, TenantManifestSpec,
};

/// Default poll interval for `/etc/waddle/tenants` ConfigMap hot-reload.
pub const TENANTS_DIR_RELOAD_INTERVAL: Duration = Duration::from_secs(5);

/// Resolved tenant identity and per-host public URLs attached to an HTTP request
/// or pinned to an XMPP WebSocket session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTenant {
    pub tenant_id: TenantId,
    /// Normalized lowercase DNS hostname matched from the HTTP `Host` header.
    pub canonical_host: String,
    /// Public HTTP(S) base URL for this request's matched hostname (no trailing slash).
    pub public_base_url: Url,
    /// Public WebSocket URL (`wss://<canonical_host>/ws` or `ws://...` in dev).
    pub public_ws_url: Url,
    /// Canonical XMPP account domain for this tenant (`tenant_id`).
    pub xmpp_domain: DomainPart,
    /// Canonical MUC component domain for this tenant (`muc.<xmpp_domain>`).
    pub muc_domain: DomainPart,
    /// Canonical Spaces component bare JID for this tenant (`spaces.<xmpp_domain>`).
    pub spaces_jid: BareJid,
    /// Owner localparts for this tenant. In multi-tenant mode they come only
    /// from the tenant's manifest: a tenant whose manifest lists none has no
    /// owners, and never inherits `WADDLE_SERVER_OWNER_LOCALPARTS`.
    pub owners: Vec<String>,
    /// Browser origins this tenant trusts, for CORS and sign-in return URLs:
    /// the origin of each of its hosts, then its manifest `corsOrigins`.
    pub trusted_origins: Vec<Origin>,
    /// Whether this tenant's accounts may authenticate with a password
    /// (SASL SCRAM-SHA-256), from the manifest's `nativeAuthEnabled`.
    pub native_auth_enabled: bool,
    /// Whether this tenant accepts XEP-0077 in-band registration, from the
    /// manifest's `registrationEnabled`.
    pub registration_enabled: bool,
}

impl ResolvedTenant {
    /// Construct a [`ResolvedTenant`] for single-tenant fallback or startup default.
    ///
    /// Native authentication starts enabled and in-band registration
    /// disabled; [`Self::with_native_accounts`] applies the server's settings.
    pub fn from_static_defaults(
        tenant_id: TenantId,
        base_url: &str,
        public_ws_url: &Url,
        xmpp_domain: DomainPart,
        muc_domain: DomainPart,
        spaces_jid: BareJid,
        owners: Vec<String>,
    ) -> anyhow::Result<Self> {
        let parsed_base = Url::parse(base_url.trim_end_matches('/'))
            .map_err(|err| anyhow::anyhow!("invalid base_url {base_url:?}: {err}"))?;
        let canonical_host = parsed_base
            .host_str()
            .map(str::to_ascii_lowercase)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| xmpp_domain.as_str().to_owned());
        Ok(Self {
            tenant_id,
            canonical_host,
            trusted_origins: vec![parsed_base.origin()],
            public_base_url: parsed_base,
            public_ws_url: public_ws_url.clone(),
            xmpp_domain,
            muc_domain,
            spaces_jid,
            owners,
            native_auth_enabled: true,
            registration_enabled: false,
        })
    }

    /// The same tenant with the server's native-account settings
    /// (`WADDLE_NATIVE_AUTH_ENABLED`, `WADDLE_REGISTRATION_ENABLED`). Only the
    /// default tenant inherits them; every other tenant takes its settings
    /// from its manifest alone.
    pub fn with_native_accounts(
        mut self,
        native_auth_enabled: bool,
        registration_enabled: bool,
    ) -> Self {
        self.native_auth_enabled = native_auth_enabled;
        self.registration_enabled = registration_enabled;
        self
    }

    /// Derive XMPP service component domains (`muc`, `spaces`, `upload`, etc.)
    /// for this tenant.
    pub fn service_domains(&self) -> XmppServiceDomains {
        XmppServiceDomains::new(
            self.xmpp_domain.as_str(),
            self.muc_domain.as_str(),
            self.spaces_jid.domain().as_str(),
        )
    }

    /// Public base URL without trailing slash.
    pub fn base_url_str(&self) -> String {
        self.public_base_url
            .as_str()
            .trim_end_matches('/')
            .to_owned()
    }

    /// Per-host OAuth/OIDC callback URL (`<public_base_url>/api/auth/callback`).
    pub fn callback_url(&self) -> String {
        format!("{}/api/auth/callback", self.base_url_str())
    }

    /// Whether the public base URL uses HTTPS (controls `Secure` cookie flag).
    pub fn is_https(&self) -> bool {
        self.public_base_url.scheme() == "https"
    }

    /// Origin of `public_base_url`.
    pub fn origin(&self) -> Origin {
        self.public_base_url.origin()
    }

    /// Whether this tenant trusts the browser `origin` (see
    /// [`Self::trusted_origins`]).
    pub fn trusts_origin(&self, origin: &Origin) -> bool {
        self.trusted_origins.contains(origin)
    }

    /// Returns `true` iff `jid`'s domain matches this tenant's `xmpp_domain`.
    pub fn owns_jid(&self, jid: &BareJid) -> bool {
        jid.domain().as_str() == self.xmpp_domain.as_str()
    }

    /// Returns `true` iff `raw_jid` parses as a bare JID belonging to this tenant.
    pub fn owns_jid_str(&self, raw_jid: &str) -> bool {
        BareJid::from_str(raw_jid).is_ok_and(|jid| self.owns_jid(&jid))
    }
}

/// Errors produced during strict HTTP `Host` extraction and tenant lookup.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum TenantHostError {
    #[error("missing Host header")]
    MissingHost,
    #[error("duplicate Host headers")]
    DuplicateHost,
    #[error("malformed Host header")]
    MalformedHost,
    #[error("unknown tenant host: {0}")]
    UnknownHost(String),
    #[error("tenant routing table unavailable")]
    InternalUnavailable,
}

impl TenantHostError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::MissingHost | Self::DuplicateHost | Self::MalformedHost => {
                StatusCode::BAD_REQUEST
            }
            Self::UnknownHost(_) => StatusCode::MISDIRECTED_REQUEST,
            Self::InternalUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            Self::MissingHost => "missing_host",
            Self::DuplicateHost => "duplicate_host",
            Self::MalformedHost => "malformed_host",
            Self::UnknownHost(_) => "unknown_host",
            Self::InternalUnavailable => "routing_unavailable",
        }
    }
}

impl IntoResponse for TenantHostError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let body = serde_json::json!({
            "error": self.error_code(),
            "message": self.to_string(),
        });
        (status, axum::Json(body)).into_response()
    }
}

/// Why a tenant manifest was left out of a [`TenantRoutingTable`]. Each one
/// disables only the tenant that manifest declares.
#[derive(Debug, Clone, Error)]
pub enum TenantRoutingError {
    #[error("invalid tenant_id '{tenant_id}': {reason}")]
    InvalidTenantId { tenant_id: String, reason: String },
    #[error("invalid hostname '{hostname}' for tenant '{tenant_id}': {reason}")]
    InvalidHostname {
        tenant_id: String,
        hostname: String,
        reason: String,
    },
    #[error("invalid auth providers for tenant '{tenant_id}': {reason}")]
    InvalidAuthProviders { tenant_id: String, reason: String },
    #[error("invalid cors origin for tenant '{tenant_id}': {reason}")]
    InvalidCorsOrigin { tenant_id: String, reason: String },
    #[error("invalid federation peer '{peer}' for tenant '{tenant_id}': {reason}")]
    InvalidFederationPeer {
        tenant_id: String,
        peer: String,
        reason: String,
    },
    #[error("tenant '{tenant_id}' is declared by more than one manifest")]
    DuplicateTenant { tenant_id: TenantId },
    #[error(
        "hostname '{hostname}' is claimed by tenant '{tenant_id}' and by {other_tenants:?}, and none of them owns it"
    )]
    DuplicateHostname {
        hostname: String,
        tenant_id: TenantId,
        other_tenants: Vec<TenantId>,
    },
    #[error("hostname '{hostname}' claimed by tenant '{tenant_id}' belongs to tenant '{owner}'")]
    HostnameOfOtherTenant {
        hostname: String,
        tenant_id: TenantId,
        owner: TenantId,
    },
    #[error("failed to provision tenant '{tenant_id}': {reason}")]
    ProvisioningFailed { tenant_id: TenantId, reason: String },
}

impl TenantRoutingError {
    fn rejection(&self) -> TenantManifestRejection {
        match self {
            Self::InvalidTenantId { .. } => TenantManifestRejection::InvalidTenantId,
            Self::InvalidHostname { .. } => TenantManifestRejection::InvalidHostname,
            Self::InvalidAuthProviders { .. } => TenantManifestRejection::InvalidAuthProviders,
            Self::InvalidCorsOrigin { .. } => TenantManifestRejection::InvalidCorsOrigin,
            Self::InvalidFederationPeer { .. } => TenantManifestRejection::InvalidFederationPeer,
            Self::DuplicateTenant { .. } => TenantManifestRejection::DuplicateTenant,
            Self::DuplicateHostname { .. } => TenantManifestRejection::DuplicateHostname,
            Self::HostnameOfOtherTenant { .. } => TenantManifestRejection::HostnameOfOtherTenant,
            Self::ProvisioningFailed { .. } => TenantManifestRejection::ProvisioningFailed,
        }
    }
}

/// A tenant manifest left out of a routing table.
#[derive(Debug, Clone)]
pub struct RejectedTenant {
    /// The manifest's `tenantId` as written.
    pub tenant_id: String,
    pub error: TenantRoutingError,
}

/// Immutable snapshot of host-to-tenant routing entries.
#[derive(Debug, Clone)]
pub struct TenantRoutingTable {
    by_host: HashMap<String, ResolvedTenant>,
    /// Every tenant served: those with an accepted manifest, plus the
    /// default tenant.
    tenants: HashSet<TenantId>,
    /// Tenants served from an accepted manifest.
    manifest_tenants: HashSet<TenantId>,
    /// Sign-in providers declared by each tenant manifest. Swapped together
    /// with the host map so a request never sees hosts and providers from
    /// different manifest generations.
    auth_providers: HashMap<TenantId, Arc<ProviderRegistry>>,
    /// The tenants each tenant's manifest lists as federation peers
    /// (`federation.peers`). Two tenants federate only when each lists the
    /// other; see [`TenantHostResolver::co_hosted_federation`].
    federation_peers: HashMap<TenantId, HashSet<TenantId>>,
    rejected: Vec<RejectedTenant>,
}

impl TenantRoutingTable {
    pub fn get_by_host(&self, normalized_host: &str) -> Option<&ResolvedTenant> {
        self.by_host.get(normalized_host)
    }

    pub fn tenant_ids(&self) -> &HashSet<TenantId> {
        &self.tenants
    }

    pub fn host_count(&self) -> usize {
        self.by_host.len()
    }

    /// Sign-in providers declared for `tenant_id`, or `None` when its
    /// manifest declares none.
    pub fn auth_providers(&self, tenant_id: &TenantId) -> Option<Arc<ProviderRegistry>> {
        self.auth_providers.get(tenant_id).map(Arc::clone)
    }

    /// Manifests left out of this table, with the reason for each.
    pub fn rejected_tenants(&self) -> &[RejectedTenant] {
        &self.rejected
    }

    /// Whether `spec` is the manifest this table serves its tenant from.
    pub fn serves_manifest(&self, spec: &TenantManifestSpec) -> bool {
        TenantId::parse(&spec.tenant_id).is_ok_and(|id| self.manifest_tenants.contains(&id))
    }

    /// Log and count every rejected manifest of this table.
    pub fn report_rejected_tenants(&self) {
        for rejected in &self.rejected {
            warn!(
                tenant_id = %rejected.tenant_id,
                error = %rejected.error,
                "tenant disabled; the other tenants are served without it"
            );
            waddle_xmpp::telemetry::reliability::add_tenant_manifest_rejected(
                rejected.error.rejection(),
            );
        }
    }
}

/// One manifest validated on its own, before host claims across tenants are
/// settled.
struct TenantCandidate {
    tenant_id: TenantId,
    xmpp_domain: DomainPart,
    muc_domain: DomainPart,
    spaces_jid: BareJid,
    owners: Vec<String>,
    cors_origins: Vec<Origin>,
    hosts: Vec<String>,
    auth_providers: Option<Arc<ProviderRegistry>>,
    federation_peers: HashSet<TenantId>,
    native_auth_enabled: bool,
    registration_enabled: bool,
}

/// Thread-safe host-to-tenant resolver shared across HTTP handlers, CORS, and
/// WebSocket upgrades.
#[derive(Debug)]
pub struct TenantHostResolver {
    multi_tenant: bool,
    fallback: ResolvedTenant,
    table: RwLock<Arc<TenantRoutingTable>>,
}

impl TenantHostResolver {
    /// Create a single-tenant resolver (dev/test mode when `WADDLE_TENANTS_DIR`
    /// is unset): accepts requests even for localhost/pod-IP hosts by falling
    /// back to `fallback`.
    pub fn single_tenant(fallback: ResolvedTenant) -> Self {
        let mut by_host = HashMap::new();
        let mut tenants = HashSet::new();
        tenants.insert(fallback.tenant_id.clone());
        by_host.insert(fallback.canonical_host.clone(), fallback.clone());
        Self {
            multi_tenant: false,
            fallback,
            table: RwLock::new(Arc::new(TenantRoutingTable {
                by_host,
                tenants,
                manifest_tenants: HashSet::new(),
                auth_providers: HashMap::new(),
                federation_peers: HashMap::new(),
                rejected: Vec::new(),
            })),
        }
    }

    /// Create a strict multi-tenant resolver (`WADDLE_TENANTS_DIR` configured):
    /// unknown or IP-literal `Host` headers fail closed with HTTP 421.
    ///
    /// Invalid manifests are left out (see
    /// [`TenantRoutingTable::rejected_tenants`]); the resolver serves the
    /// others. The default tenant's owners come only from its manifest, so
    /// `fallback`'s owners are dropped.
    pub fn multi_tenant(mut fallback: ResolvedTenant, manifests: &[TenantManifestSpec]) -> Self {
        fallback.owners.clear();
        let resolver = Self {
            multi_tenant: true,
            fallback,
            table: RwLock::new(Arc::new(TenantRoutingTable {
                by_host: HashMap::new(),
                tenants: HashSet::new(),
                manifest_tenants: HashSet::new(),
                auth_providers: HashMap::new(),
                federation_peers: HashMap::new(),
                rejected: Vec::new(),
            })),
        };
        let table = resolver.build_table(manifests);
        resolver.replace_table(table);
        resolver
    }

    pub fn is_multi_tenant(&self) -> bool {
        self.multi_tenant
    }

    pub fn fallback(&self) -> ResolvedTenant {
        self.fallback.clone()
    }

    /// Whether the default tenant's static configuration allows password
    /// sign-in (`WADDLE_NATIVE_AUTH_ENABLED`).
    pub fn default_native_auth_enabled(&self) -> bool {
        self.fallback.native_auth_enabled
    }

    /// Alias for [`Self::fallback`].
    pub fn fallback_tenant(&self) -> ResolvedTenant {
        self.fallback.clone()
    }

    /// Return the current immutable routing snapshot.
    pub fn snapshot(&self) -> Result<Arc<TenantRoutingTable>, TenantHostError> {
        self.table
            .read()
            .map(|guard| Arc::clone(&guard))
            .map_err(|_| TenantHostError::InternalUnavailable)
    }

    /// Atomically replace the active routing table.
    pub fn replace_table(&self, next: TenantRoutingTable) {
        if let Ok(mut guard) = self.table.write() {
            *guard = Arc::new(next);
        } else {
            error!("TenantHostResolver lock poisoned; refusing to recover poisoned state");
        }
    }

    /// Whether a browser request with HTTP `Origin` header `origin` may be
    /// answered cross-origin: the request's own tenant (resolved from its
    /// `Host`) must trust the origin. One tenant's web origins are never
    /// trusted on another tenant's hosts, and a request whose `Host` names
    /// no tenant trusts no origin.
    pub fn request_trusts_origin(
        &self,
        headers: &HeaderMap,
        uri: &Uri,
        origin: &HeaderValue,
    ) -> bool {
        let Ok(tenant) = self.resolve_request(headers, uri) else {
            return false;
        };
        origin
            .to_str()
            .ok()
            .and_then(|raw| Url::parse(raw.trim()).ok())
            .is_some_and(|url| tenant.trusts_origin(&url.origin()))
    }

    /// Return the primary public base URL (without trailing slash) for a
    /// tenant's XMPP domain, if registered in the active routing table.
    pub fn base_url_for_domain(&self, xmpp_domain: &str) -> Option<String> {
        let table = self.snapshot().ok()?;
        if let Some(tenant) = table.by_host.get(xmpp_domain) {
            if tenant.xmpp_domain.as_str() == xmpp_domain {
                return Some(tenant.base_url_str());
            }
        }
        table
            .by_host
            .values()
            .filter(|tenant| tenant.xmpp_domain.as_str() == xmpp_domain)
            // Deterministic across hash-map orders: the default tenant's
            // own host first, then the lexically smallest host.
            .min_by_key(|tenant| {
                (
                    tenant.canonical_host != self.fallback.canonical_host,
                    tenant.canonical_host.clone(),
                )
            })
            .map(ResolvedTenant::base_url_str)
    }

    /// The public base URL (without trailing slash) that links the server
    /// generates for accounts of `xmpp_domain` use, such as cached link
    /// preview media: the default tenant's own host (`WADDLE_BASE_URL`), or
    /// another active tenant's primary host. `None` for a domain no active
    /// tenant serves.
    pub fn public_base_url_for_domain(&self, xmpp_domain: &str) -> Option<String> {
        if xmpp_domain == self.fallback.xmpp_domain.as_str() {
            return Some(self.fallback.base_url_str());
        }
        self.base_url_for_domain(xmpp_domain)
    }

    /// The account domain of the active tenant `domain` belongs to: the
    /// tenant's own XMPP domain, its MUC service, or one of its other
    /// service components.
    pub fn tenant_account_domain(&self, domain: &str) -> Option<String> {
        if domain == self.fallback.muc_domain.as_str() {
            return Some(self.fallback.xmpp_domain.as_str().to_owned());
        }
        self.infer_tenant_id_from_jid(domain)
            .map(|tenant| tenant.as_str().to_owned())
    }

    /// Returns `true` if `domain` is an active tenant XMPP domain in the
    /// current routing table (updates automatically on `/etc/waddle/tenants`
    /// hot-reload).
    pub fn contains_tenant_domain(&self, domain: &str) -> bool {
        let Ok(table) = self.snapshot() else {
            return false;
        };
        table.tenants.iter().any(|tid| tid.as_str() == domain)
    }

    /// Infer the active [`TenantId`] from a bare JID or component address
    /// (`alice@example.waddle.social`, `room@muc.example.waddle.social`,
    /// `spaces.example.waddle.social`, or `example.waddle.social`).
    ///
    /// Returns `None` if `raw` does not identify a currently active tenant.
    pub fn infer_tenant_id_from_jid(&self, raw: &str) -> Option<TenantId> {
        let table = self.snapshot().ok()?;
        let domain_candidate = if let Ok(bare) = BareJid::from_str(raw) {
            bare.domain().as_str().to_owned()
        } else {
            raw.trim().to_ascii_lowercase()
        };
        if let Some(tid) = table
            .tenants
            .iter()
            .find(|tid| tid.as_str() == domain_candidate)
        {
            return Some(tid.clone());
        }
        for prefix in [
            "muc.",
            "spaces.",
            "upload.",
            "community.",
            "extensions.",
            "push.",
        ] {
            if let Some(stripped) = domain_candidate.strip_prefix(prefix) {
                if let Some(tid) = table.tenants.iter().find(|tid| tid.as_str() == stripped) {
                    return Some(tid.clone());
                }
            }
        }
        None
    }

    /// Resolve a request's [`ResolvedTenant`] strictly from HTTP `Host` (or
    /// HTTP/2 `:authority`). Never inspects `X-Forwarded-Host`.
    pub fn resolve_request(
        &self,
        headers: &HeaderMap,
        uri: &Uri,
    ) -> Result<ResolvedTenant, TenantHostError> {
        let normalized_host = extract_normalized_host(headers, uri, self.multi_tenant)?;
        let table = self.snapshot()?;
        if let Some(resolved) = table.get_by_host(&normalized_host) {
            return Ok(resolved.clone());
        }
        if self.multi_tenant {
            return Err(TenantHostError::UnknownHost(normalized_host));
        }
        Ok(self.fallback.clone())
    }

    /// Build a new [`TenantRoutingTable`] from loaded manifests.
    ///
    /// Each manifest is validated on its own; one that is invalid, duplicates
    /// another tenant's declaration, or claims a hostname another tenant owns
    /// is left out with its reason in [`TenantRoutingTable::rejected_tenants`],
    /// and every other tenant is still served. Building never changes the
    /// active table.
    pub fn build_table(&self, manifests: &[TenantManifestSpec]) -> TenantRoutingTable {
        self.build_table_excluding(manifests, &HashSet::new())
    }

    /// [`Self::build_table`], leaving out the manifests of `excluded` tenants.
    /// Excluded tenants still own their XMPP domain as a hostname.
    fn build_table_excluding(
        &self,
        manifests: &[TenantManifestSpec],
        excluded: &HashSet<TenantId>,
    ) -> TenantRoutingTable {
        let incumbent = self.snapshot().ok();
        let default_tenant = self.fallback.tenant_id.clone();
        let mut rejected = Vec::new();

        // Every tenant some manifest declares owns its XMPP domain as a
        // hostname, even when its manifest is rejected.
        let mut declared: HashSet<TenantId> = manifests
            .iter()
            .filter_map(|spec| TenantId::parse(&spec.tenant_id).ok())
            .collect();
        declared.insert(default_tenant.clone());

        let mut candidates = Vec::new();
        for spec in manifests {
            if TenantId::parse(&spec.tenant_id).is_ok_and(|id| excluded.contains(&id)) {
                continue;
            }
            match self.tenant_candidate(spec) {
                Ok(candidate) => candidates.push(candidate),
                Err(error) => rejected.push(RejectedTenant {
                    tenant_id: spec.tenant_id.clone(),
                    error,
                }),
            }
        }

        // A tenant declared twice is ambiguous: serve neither declaration.
        let mut declarations: HashMap<TenantId, usize> = HashMap::new();
        for candidate in &candidates {
            *declarations.entry(candidate.tenant_id.clone()).or_default() += 1;
        }
        candidates.retain(|candidate| {
            if declarations[&candidate.tenant_id] < 2 {
                return true;
            }
            rejected.push(RejectedTenant {
                tenant_id: candidate.tenant_id.to_string(),
                error: TenantRoutingError::DuplicateTenant {
                    tenant_id: candidate.tenant_id.clone(),
                },
            });
            false
        });

        // Settle every hostname claim. `BTreeMap` keeps the first conflict
        // reported for a tenant stable across builds.
        let mut claims: BTreeMap<String, Vec<TenantId>> = BTreeMap::new();
        for candidate in &candidates {
            for host in &candidate.hosts {
                claims
                    .entry(host.clone())
                    .or_default()
                    .push(candidate.tenant_id.clone());
            }
        }
        let mut conflicts: HashMap<TenantId, TenantRoutingError> = HashMap::new();
        for (host, claimants) in &claims {
            let owner = self.hostname_owner(host, &declared, incumbent.as_deref(), claimants);
            match owner {
                Some(owner) => {
                    for claimant in claimants.iter().filter(|claimant| **claimant != owner) {
                        conflicts.entry(claimant.clone()).or_insert_with(|| {
                            TenantRoutingError::HostnameOfOtherTenant {
                                hostname: host.clone(),
                                tenant_id: claimant.clone(),
                                owner: owner.clone(),
                            }
                        });
                    }
                }
                None if claimants.len() > 1 => {
                    for claimant in claimants {
                        conflicts.entry(claimant.clone()).or_insert_with(|| {
                            TenantRoutingError::DuplicateHostname {
                                hostname: host.clone(),
                                tenant_id: claimant.clone(),
                                other_tenants: claimants
                                    .iter()
                                    .filter(|other| *other != claimant)
                                    .cloned()
                                    .collect(),
                            }
                        });
                    }
                }
                None => {}
            }
        }
        candidates.retain(|candidate| match conflicts.remove(&candidate.tenant_id) {
            Some(error) => {
                rejected.push(RejectedTenant {
                    tenant_id: candidate.tenant_id.to_string(),
                    error,
                });
                false
            }
            None => true,
        });

        let mut by_host: HashMap<String, ResolvedTenant> = HashMap::new();
        let mut tenants: HashSet<TenantId> = HashSet::new();
        let mut manifest_tenants: HashSet<TenantId> = HashSet::new();
        let mut auth_providers: HashMap<TenantId, Arc<ProviderRegistry>> = HashMap::new();
        let mut federation_peers: HashMap<TenantId, HashSet<TenantId>> = HashMap::new();
        for candidate in candidates {
            let mut hosts = candidate.hosts;
            // The default tenant always serves its own host (e.g.
            // `next.apps.waddle.chat`), with its manifest's settings.
            if candidate.tenant_id == default_tenant
                && !hosts.contains(&self.fallback.canonical_host)
            {
                hosts.push(self.fallback.canonical_host.clone());
            }
            let mut trusted_origins: Vec<Origin> = Vec::new();
            let urls: Vec<(String, Url, Url)> = hosts
                .into_iter()
                .map(|host| {
                    let (base, ws) = build_tenant_urls(&host, &self.fallback);
                    (host, base, ws)
                })
                .collect();
            for origin in urls
                .iter()
                .map(|(_, base, _)| base.origin())
                .chain(candidate.cors_origins)
            {
                if !trusted_origins.contains(&origin) {
                    trusted_origins.push(origin);
                }
            }
            for (host, public_base_url, public_ws_url) in urls {
                by_host.insert(
                    host.clone(),
                    ResolvedTenant {
                        tenant_id: candidate.tenant_id.clone(),
                        canonical_host: host,
                        public_base_url,
                        public_ws_url,
                        xmpp_domain: candidate.xmpp_domain.clone(),
                        muc_domain: candidate.muc_domain.clone(),
                        spaces_jid: candidate.spaces_jid.clone(),
                        owners: candidate.owners.clone(),
                        trusted_origins: trusted_origins.clone(),
                        native_auth_enabled: candidate.native_auth_enabled,
                        registration_enabled: candidate.registration_enabled,
                    },
                );
            }
            if let Some(registry) = candidate.auth_providers {
                auth_providers.insert(candidate.tenant_id.clone(), registry);
            }
            if !candidate.federation_peers.is_empty() {
                federation_peers.insert(candidate.tenant_id.clone(), candidate.federation_peers);
            }
            tenants.insert(candidate.tenant_id.clone());
            manifest_tenants.insert(candidate.tenant_id);
        }

        // Without an accepted manifest the default tenant is still served on
        // its own host, from the server's static configuration.
        tenants.insert(default_tenant);
        by_host
            .entry(self.fallback.canonical_host.clone())
            .or_insert_with(|| self.fallback.clone());

        TenantRoutingTable {
            by_host,
            tenants,
            manifest_tenants,
            auth_providers,
            federation_peers,
            rejected,
        }
    }

    /// Validate one manifest on its own.
    fn tenant_candidate(
        &self,
        spec: &TenantManifestSpec,
    ) -> Result<TenantCandidate, TenantRoutingError> {
        let invalid_id = |reason: String| TenantRoutingError::InvalidTenantId {
            tenant_id: spec.tenant_id.clone(),
            reason,
        };
        let tenant_id =
            TenantId::parse(&spec.tenant_id).map_err(|err| invalid_id(err.to_string()))?;
        let xmpp_domain =
            DomainPart::from_str(tenant_id.as_str()).map_err(|err| invalid_id(err.to_string()))?;
        let is_default = tenant_id == self.fallback.tenant_id;
        let (muc_domain, spaces_jid) = if is_default {
            (
                self.fallback.muc_domain.clone(),
                self.fallback.spaces_jid.clone(),
            )
        } else {
            let muc = DomainPart::from_str(&format!("muc.{}", tenant_id.as_str()))
                .map_err(|err| invalid_id(format!("invalid derived muc domain: {err}")))?;
            let spaces = BareJid::from_str(&format!("spaces.{}", tenant_id.as_str()))
                .map_err(|err| invalid_id(format!("invalid derived spaces JID: {err}")))?;
            (muc, spaces)
        };

        let mut cors_origins: Vec<Origin> = Vec::new();
        for entry in &spec.cors_origins {
            let origin =
                crate::auth::redirect::parse_trusted_origin(entry.trim()).map_err(|err| {
                    TenantRoutingError::InvalidCorsOrigin {
                        tenant_id: spec.tenant_id.clone(),
                        reason: err.to_string(),
                    }
                })?;
            if !cors_origins.contains(&origin) {
                cors_origins.push(origin);
            }
        }

        let auth_providers = if spec.auth_providers.is_empty() {
            None
        } else {
            let registry = ProviderRegistry::try_from_tenant_specs(spec.auth_providers.clone())
                .map_err(|err| TenantRoutingError::InvalidAuthProviders {
                    tenant_id: spec.tenant_id.clone(),
                    reason: err.to_string(),
                })?;
            Some(Arc::new(registry))
        };

        let federation_peers = federation_peers_of(spec, &tenant_id)?;

        let raw_hosts: Vec<&str> = if spec.hostnames.is_empty() {
            vec![tenant_id.as_str()]
        } else {
            spec.hostnames.iter().map(String::as_str).collect()
        };
        let mut hosts: Vec<String> = Vec::new();
        for raw_host in raw_hosts {
            let host = normalize_manifest_hostname(raw_host).map_err(|reason| {
                TenantRoutingError::InvalidHostname {
                    tenant_id: spec.tenant_id.clone(),
                    hostname: raw_host.to_owned(),
                    reason,
                }
            })?;
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }

        // Only the default tenant inherits the server's native-account
        // settings; every other tenant has them off unless its manifest
        // turns them on.
        let (native_auth_default, registration_default) = if is_default {
            (
                self.fallback.native_auth_enabled,
                self.fallback.registration_enabled,
            )
        } else {
            (false, false)
        };

        Ok(TenantCandidate {
            tenant_id,
            xmpp_domain,
            muc_domain,
            spaces_jid,
            owners: spec.owners.clone(),
            cors_origins,
            hosts,
            auth_providers,
            federation_peers,
            native_auth_enabled: spec.native_auth_enabled.unwrap_or(native_auth_default),
            registration_enabled: spec.registration_enabled.unwrap_or(registration_default),
        })
    }

    /// The tenant `host` belongs to regardless of who else claims it, if any.
    fn hostname_owner(
        &self,
        host: &str,
        declared: &HashSet<TenantId>,
        incumbent: Option<&TenantRoutingTable>,
        claimants: &[TenantId],
    ) -> Option<TenantId> {
        if host == self.fallback.canonical_host {
            return Some(self.fallback.tenant_id.clone());
        }
        if let Some(owner) = declared.iter().find(|tenant| tenant.as_str() == host) {
            return Some(owner.clone());
        }
        incumbent
            .and_then(|table| table.get_by_host(host))
            .map(|entry| entry.tenant_id.clone())
            .filter(|tenant| claimants.contains(tenant))
    }

    /// Build the routing table for `manifests`, provisioning every tenant it
    /// would serve (with `provision`) before returning it.
    ///
    /// A tenant whose provisioning fails is rejected
    /// ([`TenantRoutingError::ProvisioningFailed`]) and the table is rebuilt
    /// without it, until every served tenant is provisioned. The default
    /// tenant is always served; a failure to provision it is only logged.
    pub async fn build_provisioned_table<F, Fut>(
        &self,
        manifests: &[TenantManifestSpec],
        mut provision: F,
    ) -> TenantRoutingTable
    where
        F: FnMut(TenantId, Option<TenantAuthzStoreRef>) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let mut provisioned: HashSet<TenantId> = HashSet::new();
        let mut excluded: HashSet<TenantId> = HashSet::new();
        let mut failures: Vec<RejectedTenant> = Vec::new();
        loop {
            let mut table = self.build_table_excluding(manifests, &excluded);
            let mut pending: Vec<TenantId> = table
                .tenants
                .iter()
                .filter(|tenant| !provisioned.contains(*tenant))
                .cloned()
                .collect();
            if pending.is_empty() {
                table.rejected.extend(failures);
                return table;
            }
            pending.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            for tenant in pending {
                let store_ref = manifests
                    .iter()
                    .filter(|spec| table.serves_manifest(spec))
                    .find(|spec| TenantId::parse(&spec.tenant_id).is_ok_and(|id| id == tenant))
                    .and_then(openfga_store_ref);
                match provision(tenant.clone(), store_ref).await {
                    Ok(()) => {
                        provisioned.insert(tenant);
                    }
                    Err(reason) if tenant == self.fallback.tenant_id => {
                        warn!(tenant_id = %tenant, %reason, "failed to provision the default tenant; it stays served");
                        provisioned.insert(tenant);
                    }
                    Err(reason) => {
                        failures.push(RejectedTenant {
                            tenant_id: tenant.to_string(),
                            error: TenantRoutingError::ProvisioningFailed {
                                tenant_id: tenant.clone(),
                                reason,
                            },
                        });
                        excluded.insert(tenant);
                    }
                }
            }
        }
    }
}

/// Provision one tenant's stores: register its pre-provisioned OpenFGA store
/// (when its manifest names one), then ensure its Turso database and OpenFGA
/// binding.
pub async fn provision_tenant(
    tenant_registry: Option<&ServerTenantRegistry>,
    permission_backend: Option<&Arc<dyn PermissionBackend>>,
    tenant_id: TenantId,
    store_ref: Option<TenantAuthzStoreRef>,
) -> Result<(), String> {
    if let (Some(backend), Some(store_ref)) = (permission_backend, store_ref) {
        backend
            .register_tenant_store_ref(store_ref)
            .map_err(|err| format!("failed to register OpenFGA store ref: {err}"))?;
    }
    if let Some(registry) = tenant_registry {
        registry
            .ensure_tenant(&tenant_id)
            .await
            .map_err(|err| format!("failed to ensure Turso/OpenFGA store: {err}"))?;
    }
    Ok(())
}

/// Federation between the tenants this server hosts ("co-hosted" tenants).
///
/// A tenant's accounts reach another tenant of the same process only as
/// remote principals of that tenant, never as its accounts: see
/// `server::routes::websocket::co_hosted_rooms`.
impl TenantHostResolver {
    /// Every active tenant once, the default tenant as [`Self::fallback`]
    /// describes it unless a manifest names its hosts. A single-tenant
    /// server hosts no other tenant.
    fn co_hosted_tenants(&self) -> Vec<ResolvedTenant> {
        let Ok(table) = self.snapshot() else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut tenants: Vec<ResolvedTenant> = table
            .by_host
            .values()
            .filter(|tenant| table.tenants.contains(&tenant.tenant_id))
            .filter(|tenant| seen.insert(tenant.tenant_id.clone()))
            .cloned()
            .collect();
        if seen.insert(self.fallback.tenant_id.clone()) {
            tenants.push(self.fallback.clone());
        }
        tenants.sort_by(|a, b| a.tenant_id.as_str().cmp(b.tenant_id.as_str()));
        tenants
    }

    /// The active tenant whose accounts live at `domain`, on a multi-tenant
    /// server.
    pub fn co_hosted_tenant_for_domain(&self, domain: &str) -> Option<ResolvedTenant> {
        if !self.multi_tenant {
            return None;
        }
        self.co_hosted_tenants()
            .into_iter()
            .find(|tenant| tenant.xmpp_domain.as_str() == domain)
    }

    /// The active tenant whose MUC service is `muc_domain`, on a
    /// multi-tenant server.
    pub fn co_hosted_tenant_for_muc(&self, muc_domain: &str) -> Option<ResolvedTenant> {
        if !self.multi_tenant {
            return None;
        }
        self.co_hosted_tenants()
            .into_iter()
            .find(|tenant| tenant.muc_domain.as_str() == muc_domain)
    }

    /// Whether the tenants `a` and `b` federate: they are distinct active
    /// tenants of this multi-tenant server and each lists the other in its
    /// manifest's `federation.peers`.
    pub fn co_hosted_federation(&self, a: &TenantId, b: &TenantId) -> bool {
        if !self.multi_tenant || a == b {
            return false;
        }
        let Ok(table) = self.snapshot() else {
            return false;
        };
        let active = |tenant: &TenantId| {
            table.tenants.contains(tenant) || *tenant == self.fallback.tenant_id
        };
        let lists = |from: &TenantId, to: &TenantId| {
            table
                .federation_peers
                .get(from)
                .is_some_and(|peers| peers.contains(to))
        };
        active(a) && active(b) && lists(a, b) && lists(b, a)
    }

    /// Whether either of the tenants `a` and `b` lists the other in its
    /// manifest's `federation.peers`, whether or not the other lists it
    /// back: a pair neither names stays outside co-hosted federation.
    pub fn co_hosted_federation_listed(&self, a: &TenantId, b: &TenantId) -> bool {
        if !self.multi_tenant || a == b {
            return false;
        }
        let Ok(table) = self.snapshot() else {
            return false;
        };
        let lists = |from: &TenantId, to: &TenantId| {
            table
                .federation_peers
                .get(from)
                .is_some_and(|peers| peers.contains(to))
        };
        lists(a, b) || lists(b, a)
    }

    /// The active tenants `tenant` federates with
    /// ([`Self::co_hosted_federation`]).
    pub fn co_hosted_peers(&self, tenant: &TenantId) -> Vec<ResolvedTenant> {
        if !self.multi_tenant {
            return Vec::new();
        }
        self.co_hosted_tenants()
            .into_iter()
            .filter(|peer| self.co_hosted_federation(tenant, &peer.tenant_id))
            .collect()
    }
}

/// The federation peers `spec` lists, each a canonical tenant id other than
/// the tenant's own.
fn federation_peers_of(
    spec: &TenantManifestSpec,
    tenant_id: &TenantId,
) -> Result<HashSet<TenantId>, TenantRoutingError> {
    let invalid = |peer: &str, reason: String| TenantRoutingError::InvalidFederationPeer {
        tenant_id: spec.tenant_id.clone(),
        peer: peer.to_owned(),
        reason,
    };
    let mut peers = HashSet::new();
    for raw in &spec.federation.peers {
        let peer = TenantId::parse(raw).map_err(|err| invalid(raw, err.to_string()))?;
        if peer.as_str() != raw {
            return Err(invalid(raw, "not in canonical form".to_owned()));
        }
        if peer == *tenant_id {
            return Err(invalid(
                raw,
                "a tenant does not federate with itself".to_owned(),
            ));
        }
        peers.insert(peer);
    }
    Ok(peers)
}

fn build_tenant_urls(canonical_host: &str, fallback: &ResolvedTenant) -> (Url, Url) {
    let use_insecure =
        canonical_host == fallback.canonical_host && fallback.public_base_url.scheme() == "http";
    let http_scheme = if use_insecure { "http" } else { "https" };
    let ws_scheme = if use_insecure { "ws" } else { "wss" };

    let base_str = if canonical_host == fallback.canonical_host {
        fallback.base_url_str()
    } else {
        format!("{http_scheme}://{canonical_host}")
    };
    let ws_str = if canonical_host == fallback.canonical_host && use_insecure {
        fallback.public_ws_url.as_str().to_owned()
    } else {
        format!("{ws_scheme}://{canonical_host}/ws")
    };

    let base = Url::parse(&base_str).unwrap_or_else(|_| fallback.public_base_url.clone());
    let ws = Url::parse(&ws_str).unwrap_or_else(|_| fallback.public_ws_url.clone());
    (base, ws)
}

fn normalize_manifest_hostname(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("hostname must not be empty".to_owned());
    }
    if trimmed.contains('*') || trimmed.ends_with('.') || trimmed.contains(':') {
        return Err(
            "hostname must be a plain FQDN without wildcards, port, or trailing dot".to_owned(),
        );
    }
    if trimmed.parse::<IpAddr>().is_ok() {
        return Err("IP literals are not valid tenant hostnames".to_owned());
    }
    let lowered = trimmed.to_ascii_lowercase();
    if lowered != trimmed {
        return Err("hostname must be lowercase".to_owned());
    }
    CanonicalDomain::parse_canonical(&lowered)
        .map_err(|err| format!("not a canonical DNS domain: {err}"))?;
    Ok(lowered)
}

/// Strictly extract and normalize the request hostname from the HTTP `Host`
/// header (or HTTP/2 `:authority` if no `Host` header is present).
///
/// - Never consults `X-Forwarded-Host` or other proxy headers.
/// - Rejects duplicate `Host` headers (`DuplicateHost` -> HTTP 400).
/// - Rejects missing or malformed `Host` headers (`MissingHost` / `MalformedHost` -> HTTP 400).
/// - In `multi_tenant` mode: strips only standard `:80`/`:443` ports, rejects
///   non-standard ports and IP literals (`UnknownHost` -> HTTP 421).
pub fn extract_normalized_host(
    headers: &HeaderMap,
    uri: &Uri,
    multi_tenant: bool,
) -> Result<String, TenantHostError> {
    let mut host_values = headers.get_all(header::HOST).iter();
    let raw_authority = match (host_values.next(), host_values.next()) {
        (Some(_), Some(_)) => return Err(TenantHostError::DuplicateHost),
        (Some(value), None) => value.to_str().map_err(|_| TenantHostError::MalformedHost)?,
        (None, _) => match uri.authority() {
            Some(authority) => authority.as_str(),
            None => {
                if multi_tenant {
                    return Err(TenantHostError::MissingHost);
                }
                return Ok(String::new());
            }
        },
    };

    if raw_authority.is_empty()
        || raw_authority.chars().any(char::is_whitespace)
        || raw_authority.contains('@')
        || raw_authority.contains('/')
        || raw_authority.contains('?')
        || raw_authority.contains('#')
        || raw_authority.contains('*')
    {
        return Err(TenantHostError::MalformedHost);
    }

    // Handle IPv6 bracketed literals (`[::1]` or `[::1]:443`).
    if raw_authority.starts_with('[') {
        let Some(end_bracket) = raw_authority.find(']') else {
            return Err(TenantHostError::MalformedHost);
        };
        let ip_inner = &raw_authority[1..end_bracket];
        if ip_inner.parse::<IpAddr>().is_err() {
            return Err(TenantHostError::MalformedHost);
        }
        let rest = &raw_authority[end_bracket + 1..];
        if !rest.is_empty() {
            let Some(port_str) = rest.strip_prefix(':') else {
                return Err(TenantHostError::MalformedHost);
            };
            if port_str.parse::<u16>().is_err() {
                return Err(TenantHostError::MalformedHost);
            }
        }
        if multi_tenant {
            return Err(TenantHostError::UnknownHost(
                raw_authority.to_ascii_lowercase(),
            ));
        }
        return Ok(raw_authority.to_ascii_lowercase());
    }

    let (host_part, port_opt) = match raw_authority.rsplit_once(':') {
        Some((h, p)) => {
            if h.contains(':') {
                // Unbracketed multi-colon authority is malformed.
                return Err(TenantHostError::MalformedHost);
            }
            let port = p
                .parse::<u16>()
                .map_err(|_| TenantHostError::MalformedHost)?;
            (h, Some(port))
        }
        None => (raw_authority, None),
    };

    if host_part.is_empty() || host_part.ends_with('.') || host_part.starts_with('.') {
        return Err(TenantHostError::MalformedHost);
    }

    let lowered = host_part.to_ascii_lowercase();
    if lowered.parse::<IpAddr>().is_ok() {
        if multi_tenant {
            return Err(TenantHostError::UnknownHost(lowered));
        }
        return Ok(lowered);
    }

    if multi_tenant {
        if let Some(port) = port_opt {
            if port != 80 && port != 443 {
                return Err(TenantHostError::UnknownHost(format!("{lowered}:{port}")));
            }
        }
        CanonicalDomain::parse_canonical(&lowered).map_err(|_| TenantHostError::MalformedHost)?;
    }

    Ok(lowered)
}

/// Axum middleware that strictly resolves [`ResolvedTenant`] from the HTTP
/// `Host` header and attaches it to request extensions.
pub async fn resolve_tenant_host(
    State(resolver): State<Arc<TenantHostResolver>>,
    mut request: Request,
    next: Next,
) -> Response {
    match resolver.resolve_request(request.headers(), request.uri()) {
        Ok(resolved) => {
            request.extensions_mut().insert(resolved);
            next.run(request).await
        }
        Err(err) => {
            warn!(error = %err, path = %request.uri().path(), "rejected request with invalid or unknown Host");
            err.into_response()
        }
    }
}

/// Outcome of a single `/etc/waddle/tenants` hot-reload pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TenantsReloadOutcome {
    Unchanged,
    Reloaded {
        host_count: usize,
        tenant_count: usize,
        /// Manifest files and tenants left out of the new table.
        rejected_count: usize,
    },
}

/// Perform a single hot-reload pass of `tenants_dir`.
///
/// Ordering invariant:
/// 1. Parse each manifest and build the new [`TenantRoutingTable`]; an
///    unreadable, malformed or invalid manifest, or one that claims another
///    tenant's hostname, disables only its own tenant.
/// 2. Register OpenFGA store refs and call `tenant_registry.ensure_tenant` for
///    every tenant the new table serves **before** publishing it; a tenant that
///    cannot be provisioned is left out, and the pass is retried on the next
///    tick.
/// 3. Atomically swap the new routing table into `resolver`.
/// 4. Evict (never purge) tenants removed from the prior table.
pub async fn reconcile_tenants_dir_once(
    tenants_dir: &Path,
    last_digest: &mut Option<[u8; 32]>,
    resolver: &TenantHostResolver,
    tenant_registry: Option<&ServerTenantRegistry>,
    permission_backend: Option<&Arc<dyn PermissionBackend>>,
) -> anyhow::Result<TenantsReloadOutcome> {
    let current_digest = hash_tenants_dir(tenants_dir).await?;
    if current_digest == *last_digest {
        return Ok(TenantsReloadOutcome::Unchanged);
    }

    let Some(load) = load_tenant_manifests_with_digest(tenants_dir).await? else {
        *last_digest = None;
        return Ok(TenantsReloadOutcome::Unchanged);
    };
    report_rejected_manifest_files(&load.rejected_files);

    let next_table = resolver
        .build_provisioned_table(&load.manifests, |tenant_id, store_ref| {
            provision_tenant(tenant_registry, permission_backend, tenant_id, store_ref)
        })
        .await;
    next_table.report_rejected_tenants();
    let provisioning_failed = next_table.rejected_tenants().iter().any(|rejected| {
        matches!(
            rejected.error,
            TenantRoutingError::ProvisioningFailed { .. }
        )
    });

    let previous_tenants = resolver
        .snapshot()
        .map(|snap| snap.tenant_ids().clone())
        .unwrap_or_default();
    let next_tenants = next_table.tenant_ids().clone();
    let host_count = next_table.host_count();
    let tenant_count = next_tenants.len();
    let rejected_count = load.rejected_files.len() + next_table.rejected_tenants().len();

    resolver.replace_table(next_table);
    // A provisioning failure may be transient: keep the previous digest so
    // the next tick tries again. A manifest that is merely invalid waits for
    // the directory to change.
    if !provisioning_failed {
        *last_digest = Some(load.digest);
    }

    if let Some(registry) = tenant_registry {
        let default_tenant = resolver.fallback().tenant_id;
        for removed in previous_tenants.difference(&next_tenants) {
            if removed == &default_tenant {
                continue;
            }
            if let Err(err) = registry.evict_tenant(removed).await {
                warn!(tenant_id = %removed, %err, "failed to evict removed tenant during hot-reload");
            }
        }
    }

    info!(
        host_count,
        tenant_count,
        rejected_count,
        dir = %tenants_dir.display(),
        "Hot-reloaded tenant routing table from WADDLE_TENANTS_DIR"
    );
    Ok(TenantsReloadOutcome::Reloaded {
        host_count,
        tenant_count,
        rejected_count,
    })
}

/// Spawn the background 5s `/etc/waddle/tenants` hot-reloader task.
pub fn spawn_tenants_dir_reloader(
    tenants_dir: PathBuf,
    initial_digest: Option<[u8; 32]>,
    resolver: Arc<TenantHostResolver>,
    tenant_registry: Option<Arc<ServerTenantRegistry>>,
    permission_backend: Option<Arc<dyn PermissionBackend>>,
    stop_token: CancellationToken,
) {
    tokio::spawn(async move {
        let mut last_digest = initial_digest;
        let mut ticker = tokio::time::interval(TENANTS_DIR_RELOAD_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick so startup does not re-scan at t=0.
        ticker.tick().await;
        loop {
            tokio::select! {
                () = stop_token.cancelled() => {
                    info!("Stopping WADDLE_TENANTS_DIR hot-reloader");
                    break;
                }
                _ = ticker.tick() => {
                    if let Err(err) = reconcile_tenants_dir_once(
                        &tenants_dir,
                        &mut last_digest,
                        &resolver,
                        tenant_registry.as_deref(),
                        permission_backend.as_ref(),
                    )
                    .await
                    {
                        warn!(%err, dir = %tenants_dir.display(), "WADDLE_TENANTS_DIR hot-reload failed; retaining previous routing table");
                    }
                }
            }
        }
    });
}
