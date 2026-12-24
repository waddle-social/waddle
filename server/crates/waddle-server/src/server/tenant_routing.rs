//! Strict `Host`-derived multi-tenant routing and `/etc/waddle/tenants` hot-reload.
//!
//! In multi-tenant mode (`WADDLE_TENANTS_DIR` configured), tenant-addressed HTTP
//! and WebSocket requests resolve their [`ResolvedTenant`] strictly from the HTTP
//! `Host` header (or HTTP/2 `:authority` when `Host` is absent). `X-Forwarded-Host`
//! and caller-claimed query/body/header tenant identifiers are never consulted.
//!
//! Operational endpoints (`/health`, `/healthz`, `/ready`, `/readyz`, `/metrics`,
//! `/api/v1/health`, `/.well-known/acme-challenge/*`) stay mounted on the outer
//! operational router so pod-IP kubelet probes, cluster Service scrapes, and ACME
//! HTTP-01 challenges work without a tenant `Host` header.
//! The deployment-scoped LiveKit webhook is also outside host resolution,
//! but remains application-admission gated and independently authenticates
//! and routes the signed provider event.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use jid::{BareJid, DomainPart};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use url::{Origin, Url};
use waddle_broker_core::identity::TenantId;
use waddle_broker_core::permission::PermissionBackend;
use waddle_xmpp::identity::CanonicalDomain;
use waddle_xmpp::telemetry::attributes::{
    set_served_tenants, MetricAttribute, TenantLabel, TenantManifestRejection, TenantPurgeOutcome,
};
use waddle_xmpp::telemetry::reliability::{add_tenant_manifest_rejected, add_tenant_purge_request};

use crate::auth::ProviderRegistry;
use crate::server::declared_rooms::DeclaredRooms;
use crate::server::routes::websocket::XmppServiceDomains;
use crate::server::tenancy_bootstrap::{
    extract_openfga_store_refs, ManifestScanner, ManifestSet, RejectedManifestFile,
    TenantManifestSpec,
};
use crate::server::tenant_admins::{TenantAdmins, TenantAdminsError};
use crate::server::tenant_call_settings::{DeploymentCallSettings, TenantCallSettings};
use crate::server::tenant_calls::{calls_policy_from_spec, InvalidTenantCalls};
use crate::server::tenant_purge::{TenantPurgeRequest, TenantPurgeResult};
use crate::server::tenant_quotas::TenantQuotas;
use crate::server::tenant_scope::TenantKey;
use crate::server::tenant_sfu::{
    build_dedicated_sfu, sfu_config_from_spec, DedicatedSfu, TenantSfuEnvironment,
};

/// Poll interval for `/etc/waddle/tenants` hot-reload when no filesystem
/// watcher runs, and the cadence at which a transient failure is retried.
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
    /// Canonical MUC component domain, including any default-tenant override.
    pub muc_domain: DomainPart,
    /// Canonical Spaces component bare JID for this tenant (`spaces.<xmpp_domain>`).
    pub spaces_jid: BareJid,
    /// The tenant's administrators, resolved from its manifest `admins` (for
    /// the default tenant of a manifest-less deployment,
    /// `WADDLE_SERVER_ADMINS`).
    pub admins: TenantAdmins,
    /// Extra browser origins trusted for this tenant (manifest `corsOrigins`).
    pub cors_origins: Vec<Origin>,
    /// Origin of the web app whose `/api/giphy` proxy serves this tenant's
    /// GIF search (manifest `gifProxyOrigin`, or `WADDLE_GIF_PROXY_ORIGIN`
    /// for the default tenant). Advertised in `/api/auth/session`.
    pub gif_proxy_origin: Option<Origin>,
    /// The name the tenant's server goes by (manifest `displayName`), its
    /// XEP-0030 disco#info identity name; none for the default tenant of a
    /// manifest-less deployment.
    pub display_name: Option<String>,
    /// The resource limits this tenant's manifest sets (`quotas`); the
    /// default tenant of a single-tenant deployment has none.
    pub quotas: TenantQuotas,
    /// What this tenant's manifest allows of calls (`calls`); a tenant
    /// without a manifest block has calls on and unlimited.
    pub calls: waddle_sfu::TenantCallsPolicy,
    /// Whether the tenant is identity only: its manifest declares an empty
    /// `rooms` list, so it has accounts and JIDs but runs no MUC or Spaces
    /// service. Its `muc_domain` and `spaces_jid` name withheld domains.
    pub identity_only: bool,
}

/// A manifest `displayName` as the server advertises it: trimmed, at most 64
/// characters, and none when empty or carrying a control character.
fn server_display_name(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
        .map(|name| name.chars().take(64).collect())
}

impl ResolvedTenant {
    /// Construct a [`ResolvedTenant`] for single-tenant fallback or startup default.
    pub fn from_static_defaults(
        tenant_id: TenantId,
        base_url: &str,
        public_ws_url: &Url,
        xmpp_domain: DomainPart,
        muc_domain: DomainPart,
        spaces_jid: BareJid,
        admins: TenantAdmins,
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
            public_base_url: parsed_base,
            public_ws_url: public_ws_url.clone(),
            xmpp_domain,
            muc_domain,
            spaces_jid,
            admins,
            cors_origins: Vec::new(),
            gif_proxy_origin: None,
            display_name: None,
            quotas: TenantQuotas::default(),
            calls: waddle_sfu::TenantCallsPolicy::UNRESTRICTED,
            identity_only: false,
        })
    }

    /// The accounts and room service this tenant owns for calls.
    pub(crate) fn into_call_scope(self) -> waddle_sfu::CallTenantScope {
        waddle_sfu::CallTenantScope::new(
            self.xmpp_domain,
            (!self.identity_only).then_some(self.muc_domain),
        )
    }

    /// This tenant trusting `cors_origins` as browser origins besides its own.
    pub fn with_cors_origins(mut self, cors_origins: Vec<Origin>) -> Self {
        self.cors_origins = cors_origins;
        self
    }

    /// The same tenant with its GIF search proxy set.
    #[must_use]
    pub fn with_gif_proxy_origin(mut self, gif_proxy_origin: Option<Origin>) -> Self {
        self.gif_proxy_origin = gif_proxy_origin;
        self
    }

    /// Derive XMPP service component domains (`muc`, `spaces`, `upload`, etc.)
    /// for this tenant.
    /// Whether `jid` is at this tenant: its domain is the tenant's account
    /// domain or one of its service domains (`muc.`, `spaces.`, `upload.`,
    /// `community.`, `extensions.`, `push.`).
    pub fn serves_address(&self, jid: &BareJid) -> bool {
        let domain = jid.domain().as_str();
        if self.xmpp_domain.as_str() == domain
            || self.muc_domain.as_str() == domain
            || self.spaces_jid.domain().as_str() == domain
        {
            return true;
        }
        let services = self.service_domains();
        services.upload == domain
            || services.community == domain
            || services.extensions == domain
            || services.push == domain
    }

    pub fn service_domains(&self) -> XmppServiceDomains {
        XmppServiceDomains::new(
            self.xmpp_domain.as_str(),
            self.muc_domain.as_str(),
            self.spaces_jid.domain().as_str(),
        )
        .with_identity_only(self.identity_only)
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

    /// Whether `origin` is this tenant's own origin or one of its
    /// `corsOrigins`.
    pub fn allows_origin(&self, origin: &Origin) -> bool {
        *origin == self.origin() || self.cors_origins.contains(origin)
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
    #[error("request was not resolved to a tenant")]
    TenantUnresolved,
}

impl TenantHostError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::MissingHost | Self::DuplicateHost | Self::MalformedHost => {
                StatusCode::BAD_REQUEST
            }
            Self::UnknownHost(_) | Self::TenantUnresolved => StatusCode::MISDIRECTED_REQUEST,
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
            Self::TenantUnresolved => "tenant_unresolved",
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

/// Errors building or updating a [`TenantRoutingTable`].
#[derive(Debug, Error)]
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
    #[error("invalid rooms for tenant '{tenant_id}': {reason}")]
    InvalidRooms { tenant_id: String, reason: String },
    #[error("invalid calls for tenant '{tenant_id}': {source}")]
    InvalidCalls {
        tenant_id: String,
        source: InvalidTenantCalls,
    },
    #[error("invalid admins for tenant '{tenant_id}': {source}")]
    InvalidAdmins {
        tenant_id: String,
        source: TenantAdminsError,
    },
    #[error("invalid gif proxy origin for tenant '{tenant_id}': {reason}")]
    InvalidGifProxyOrigin { tenant_id: String, reason: String },
    #[error("invalid trusted home '{home}' for tenant '{tenant_id}': {reason}")]
    InvalidTrustedHome {
        tenant_id: String,
        home: String,
        reason: String,
    },
    #[error(
        "duplicate hostname '{hostname}' claimed by both '{existing_tenant}' and '{conflicting_tenant}'"
    )]
    DuplicateHostname {
        hostname: String,
        existing_tenant: TenantId,
        conflicting_tenant: TenantId,
    },
    #[error("tenant '{tenant_id}' is declared by more than one manifest")]
    DuplicateTenant { tenant_id: String },
    #[error("hostname '{hostname}' of tenant '{tenant_id}' belongs to tenant '{owner}'")]
    HostnameOfOtherTenant {
        hostname: String,
        tenant_id: TenantId,
        owner: TenantId,
    },
}

impl TenantRoutingError {
    /// The counter reason for the manifest this error rejects.
    pub fn rejection(&self) -> TenantManifestRejection {
        match self {
            Self::InvalidTenantId { .. } => TenantManifestRejection::InvalidTenantId,
            Self::InvalidHostname { .. } => TenantManifestRejection::InvalidHostname,
            Self::InvalidAuthProviders { .. } => TenantManifestRejection::InvalidAuthProviders,
            Self::InvalidCorsOrigin { .. } => TenantManifestRejection::InvalidCorsOrigin,
            Self::InvalidRooms { .. } => TenantManifestRejection::InvalidRooms,
            Self::InvalidCalls { .. } => TenantManifestRejection::InvalidCalls,
            Self::InvalidAdmins { .. } => TenantManifestRejection::InvalidAdmins,
            Self::InvalidGifProxyOrigin { .. } => TenantManifestRejection::InvalidGifProxyOrigin,
            Self::InvalidTrustedHome { .. } => TenantManifestRejection::InvalidTrustedHome,
            Self::DuplicateHostname { .. } => TenantManifestRejection::DuplicateHostname,
            Self::DuplicateTenant { .. } => TenantManifestRejection::DuplicateTenant,
            Self::HostnameOfOtherTenant { .. } => TenantManifestRejection::HostnameOfOtherTenant,
        }
    }
}

/// A tenant manifest left out of a routing table: it disables only the tenant
/// it declares.
#[derive(Debug)]
pub struct RejectedTenant {
    /// The `tenantId` the manifest declares.
    pub tenant_id: String,
    pub error: TenantRoutingError,
    /// The whole tenant is left out. When `false` the tenant is served, but
    /// without what the error names: a hostname, or its calls.
    pub disabled: bool,
}

impl RejectedTenant {
    /// Log and count this rejection (`xmpp.tenancy.manifest.rejected`).
    pub fn record(&self) {
        if self.disabled {
            warn!(
                tenant_id = %self.tenant_id,
                error = %self.error,
                "tenant manifest rejected; its tenant is disabled and every other tenant is unaffected"
            );
        } else if matches!(self.error, TenantRoutingError::InvalidCalls { .. }) {
            warn!(
                tenant_id = %self.tenant_id,
                error = %self.error,
                "tenant calls settings rejected; the tenant is served with its calls off"
            );
        } else {
            warn!(
                tenant_id = %self.tenant_id,
                error = %self.error,
                "tenant hostname rejected; the tenant is served without it"
            );
        }
        add_tenant_manifest_rejected(self.error.rejection());
    }
}

/// Log and count each rejection, then name in one line every tenant served
/// with its calls off and why. A changed deployment bound can turn off
/// many tenants' calls at once (#3615).
pub fn record_rejections(rejected: &[RejectedTenant]) {
    for rejection in rejected {
        rejection.record();
    }
    if let Some(summary) = calls_off_summary(rejected) {
        warn!(
            summary = %summary,
            "tenants served with their calls off; check their calls settings against the deployment's bounds"
        );
    }
}

/// The tenants served with their calls off and the setting refused for each,
/// as `tenant: reason` joined by `; `, or `None` when there are none.
pub fn calls_off_summary(rejected: &[RejectedTenant]) -> Option<String> {
    let mut off: Vec<_> = rejected
        .iter()
        .filter(|rejection| !rejection.disabled)
        .filter_map(|rejection| match &rejection.error {
            TenantRoutingError::InvalidCalls { tenant_id, source } => Some((tenant_id, source)),
            _ => None,
        })
        .collect();
    // Tenant order, so a reload names them as startup did.
    off.sort_unstable_by_key(|(tenant_id, _)| *tenant_id);
    let lines: Vec<String> = off
        .into_iter()
        .map(|(tenant_id, source)| format!("{tenant_id}: {source}"))
        .collect();
    (!lines.is_empty()).then(|| lines.join("; "))
}

/// One manifest validated on its own, before it meets any other tenant.
struct ResolvedManifest {
    spec: TenantManifestSpec,
    tenant_id: TenantId,
    hosts: Vec<(String, ResolvedTenant)>,
    auth_providers: Option<Arc<ProviderRegistry>>,
    declared_rooms: Option<Arc<DeclaredRooms>>,
    sfu: Option<Arc<DedicatedSfu>>,
    /// The tenant's call settings, or why its `calls` block is refused and
    /// its calls are off.
    call_settings: Result<TenantCallSettings, InvalidTenantCalls>,
}

/// The calls policy of a tenant whose `calls` block is refused.
const CALLS_OFF: waddle_sfu::TenantCallsPolicy = waddle_sfu::TenantCallsPolicy {
    enabled: false,
    ..waddle_sfu::TenantCallsPolicy::UNRESTRICTED
};

/// Immutable snapshot of host-to-tenant routing entries.
#[derive(Debug, Clone)]
pub struct TenantRoutingTable {
    by_host: HashMap<String, ResolvedTenant>,
    tenants: HashSet<TenantId>,
    /// Sign-in providers declared by each tenant manifest. Swapped together
    /// with the host map so a request never sees hosts and providers from
    /// different manifest generations.
    auth_providers: HashMap<TenantId, Arc<ProviderRegistry>>,
    /// The rooms each tenant's manifest declares (`rooms`). A tenant absent
    /// here declares none and has [`DeclaredRooms::builtin`].
    declared_rooms: HashMap<TenantId, Arc<DeclaredRooms>>,
    /// The dedicated SFU of each tenant whose manifest has `calls.sfu`; a
    /// tenant absent here uses the shared SFU.
    sfus: HashMap<TenantId, Arc<DedicatedSfu>>,
    /// The manifests accepted into this table, by tenant.
    specs: HashMap<TenantId, TenantManifestSpec>,
    /// The call settings of each tenant with a manifest. A tenant whose
    /// `calls` block is refused is absent: its calls are off.
    call_settings: HashMap<TenantId, TenantCallSettings>,
}

impl TenantRoutingTable {
    /// The manifests accepted into this table.
    pub fn accepted_manifests(&self) -> Vec<TenantManifestSpec> {
        let mut specs: Vec<_> = self.specs.values().cloned().collect();
        specs.sort_by(|a, b| a.tenant_id.cmp(&b.tenant_id));
        specs
    }

    fn spec_of(&self, tenant_id: &TenantId) -> Option<&TenantManifestSpec> {
        self.specs.get(tenant_id)
    }

    /// The tenant `tenant_id` as this table routes it.
    pub fn tenant(&self, tenant_id: &TenantId) -> Option<&ResolvedTenant> {
        self.by_host
            .values()
            .find(|tenant| tenant.tenant_id == *tenant_id)
    }

    /// The descriptor and handle published together by this exact table.
    /// The call-binding manager must not mix a manifest from one generation
    /// with credentials from another.
    pub(crate) fn configured_sfu(
        &self,
        tenant_id: &TenantId,
    ) -> Option<(
        &crate::server::tenancy_bootstrap::TenantSfuSpec,
        Option<&Arc<DedicatedSfu>>,
    )> {
        let spec = self.spec_of(tenant_id)?.calls.as_ref()?.sfu.as_ref()?;
        Some((spec, self.sfus.get(tenant_id)))
    }

    /// Valid dedicated providers in this immutable snapshot, including
    /// providers of tenants that have temporarily disabled calls.
    pub(crate) fn companion_sfus(&self) -> impl Iterator<Item = (&TenantId, &Arc<DedicatedSfu>)> {
        self.sfus.iter()
    }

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

    /// The rooms `tenant_id`'s manifest declares, or the built-in rooms
    /// when it declares none.
    pub fn declared_rooms(&self, tenant_id: &TenantId) -> Arc<DeclaredRooms> {
        self.declared_rooms
            .get(tenant_id)
            .map_or_else(DeclaredRooms::builtin, Arc::clone)
    }

    /// `fallback`, the default tenant, with the administrators, quotas and
    /// calls policy a manifest naming it sets: the fallback is built before
    /// any manifest is read. Its manifest was validated when the table was
    /// built; a default tenant with no manifest keeps the administrators the
    /// deployment is configured with (`WADDLE_SERVER_ADMINS`).
    fn fallback_with_manifest(&self, fallback: &ResolvedTenant) -> ResolvedTenant {
        let mut tenant = fallback.clone();
        if let Some(spec) = self.spec_of(&fallback.tenant_id) {
            if let Ok(admins) = TenantAdmins::parse(&fallback.xmpp_domain, &spec.admins) {
                tenant.admins = admins;
            }
            tenant.quotas = TenantQuotas::from_spec(spec.quotas.as_ref());
            tenant.calls = calls_policy_from_spec(spec.calls.as_ref())
                .ok()
                .filter(|_| self.call_settings.contains_key(&fallback.tenant_id))
                .unwrap_or(CALLS_OFF);
            tenant.identity_only = spec.rooms.as_ref().is_some_and(Vec::is_empty);
            tenant.display_name = server_display_name(spec.display_name.as_deref());
        }
        tenant
    }

    /// Every active tenant of this table once, ordered by tenant id: the
    /// default tenant as `fallback` describes it unless a manifest names its
    /// hosts.
    pub fn served_tenants(&self, fallback: &ResolvedTenant) -> Vec<ResolvedTenant> {
        let mut seen = HashSet::new();
        let mut tenants: Vec<ResolvedTenant> = self
            .by_host
            .values()
            .filter(|tenant| self.tenants.contains(&tenant.tenant_id))
            .filter(|tenant| seen.insert(tenant.tenant_id.clone()))
            .cloned()
            .collect();
        if seen.insert(fallback.tenant_id.clone()) {
            tenants.push(self.fallback_with_manifest(fallback));
        }
        tenants.sort_by(|a, b| a.tenant_id.as_str().cmp(b.tenant_id.as_str()));
        tenants
    }
}

/// Thread-safe host-to-tenant resolver shared across HTTP handlers, CORS, and
/// WebSocket upgrades.
#[derive(Debug)]
pub struct TenantHostResolver {
    multi_tenant: bool,
    fallback: ResolvedTenant,
    table: RwLock<Arc<TenantRoutingTable>>,
    /// Counts the routing tables published by [`Self::replace_table`], so
    /// work that follows the set of tenants (seeding a tenant's topology)
    /// learns that a new table is active.
    table_generation: tokio::sync::watch::Sender<u64>,
    /// Backoff for a reload pass that could not finish
    /// ([`reconcile_tenants_dir_once`]).
    reload_retry: Mutex<Option<ReloadRetry>>,
    /// What dedicated SFUs (`calls.sfu`) are built from.
    sfu_environment: TenantSfuEnvironment,
    /// The deployment's call settings: each tenant's defaults and bounds.
    deployment_call_settings: DeploymentCallSettings,
}

/// The dedicated SFUs of the active tenants, for [`waddle_sfu::SfuRouter`].
/// A room is routed to the tenant that runs its MUC service (or whose account
/// opened a 1:1 call), the same way a webhook delivery is.
impl waddle_sfu::DedicatedSfus for TenantHostResolver {
    fn for_room(
        &self,
        owner: Option<&waddle_sfu::CallRoomOwner>,
    ) -> Option<Arc<waddle_sfu::TenantSfu>> {
        let tenant = match owner {
            Some(waddle_sfu::CallRoomOwner::MucRoom(room)) => {
                self.tenant_for_muc_domain(room.domain().as_str())
            }
            Some(waddle_sfu::CallRoomOwner::Initiator(initiator)) => {
                self.tenant_for_account_domain(initiator.domain().as_str())
            }
            None => Some(self.fallback.clone()),
        }?;
        self.dedicated_sfu(&tenant.tenant_id)
    }

    fn for_account(&self, account: &BareJid) -> Option<Arc<waddle_sfu::TenantSfu>> {
        let tenant = self.tenant_for_account_domain(account.domain().as_str())?;
        self.dedicated_sfu(&tenant.tenant_id)
    }

    fn account_route(&self, account: &BareJid) -> waddle_sfu::AccountSfuRoute {
        use waddle_sfu::AccountSfuRoute;
        let Ok(table) = self.snapshot() else {
            return AccountSfuRoute::Unavailable;
        };
        let tenant = if self.fallback.xmpp_domain.as_str() == account.domain().as_str() {
            Some(table.fallback_with_manifest(&self.fallback))
        } else {
            table
                .by_host
                .values()
                .find(|tenant| tenant.xmpp_domain.as_str() == account.domain().as_str())
                .cloned()
        };
        let Some(tenant) = tenant.filter(|tenant| tenant.calls.enabled) else {
            return AccountSfuRoute::Unavailable;
        };
        match table.configured_sfu(&tenant.tenant_id) {
            Some((_, Some(provider))) => AccountSfuRoute::Dedicated(Arc::clone(&provider.sfu)),
            Some((_, None)) => AccountSfuRoute::Unavailable,
            None => AccountSfuRoute::Shared,
        }
    }

    fn all(&self) -> Vec<Arc<waddle_sfu::TenantSfu>> {
        let Ok(table) = self.snapshot() else {
            return Vec::new();
        };
        table
            .sfus
            .values()
            .map(|dedicated| Arc::clone(&dedicated.sfu))
            .collect()
    }
}

/// A reload pass that left a transient failure behind, and when it is tried
/// again.
#[derive(Debug, Clone)]
struct ReloadRetry {
    digest: Option<[u8; 32]>,
    attempts: u32,
    next_at: Instant,
}

impl TenantHostResolver {
    /// Create a single-tenant resolver (dev/test mode when `WADDLE_TENANTS_DIR`
    /// is unset): accepts requests even for localhost/pod-IP hosts by falling
    /// back to `fallback`.
    pub fn single_tenant(fallback: ResolvedTenant) -> Self {
        Self::single_tenant_in(fallback, DeploymentCallSettings::default())
    }

    /// [`Self::single_tenant`] with the deployment's call settings.
    pub fn single_tenant_in(
        fallback: ResolvedTenant,
        deployment_call_settings: DeploymentCallSettings,
    ) -> Self {
        let sfu_environment = TenantSfuEnvironment::new(None);
        let mut by_host = HashMap::new();
        let mut tenants = HashSet::new();
        tenants.insert(fallback.tenant_id.clone());
        by_host.insert(fallback.canonical_host.clone(), fallback.clone());
        let resolver = Self {
            multi_tenant: false,
            fallback,
            table: RwLock::new(Arc::new(TenantRoutingTable {
                by_host,
                tenants,
                auth_providers: HashMap::new(),
                declared_rooms: HashMap::new(),
                sfus: HashMap::new(),
                specs: HashMap::new(),
                call_settings: HashMap::new(),
            })),
            table_generation: tokio::sync::watch::Sender::new(0),
            reload_retry: Mutex::new(None),
            sfu_environment,
            deployment_call_settings,
        };
        resolver.publish_served_tenants();
        resolver
    }

    /// Publish the ids of the tenants this resolver serves as the bounded
    /// `tenant` telemetry label set. A tenant outside it, or none, is
    /// exported as `unknown`; see
    /// [`waddle_xmpp::telemetry::attributes::TenantLabel`].
    fn publish_served_tenants(&self) {
        let tenants = self.active_tenants();
        set_served_tenants(tenants.iter().map(|tenant| &tenant.tenant_id));
    }

    /// A single-tenant resolver whose only tenant trusts the origins
    /// `trusted` lists (`WADDLE_CORS_ORIGINS`) as its `corsOrigins`.
    pub fn single_tenant_trusting(
        fallback: ResolvedTenant,
        trusted: &crate::auth::redirect::TrustedWebOrigins,
    ) -> Self {
        Self::single_tenant(fallback.with_cors_origins(trusted.extra_origins()))
    }

    /// Create a strict multi-tenant resolver (`WADDLE_TENANTS_DIR` configured):
    /// unknown or IP-literal `Host` headers fail closed with HTTP 421.
    pub fn multi_tenant(
        fallback: ResolvedTenant,
        manifests: &[TenantManifestSpec],
    ) -> Result<Self, TenantRoutingError> {
        Self::multi_tenant_in(
            fallback,
            manifests,
            TenantSfuEnvironment::new(None),
            DeploymentCallSettings::default(),
        )
    }

    /// [`Self::multi_tenant`] building dedicated SFUs in `sfu_environment`
    /// and resolving call settings against `deployment_call_settings`.
    pub fn multi_tenant_in(
        fallback: ResolvedTenant,
        manifests: &[TenantManifestSpec],
        sfu_environment: TenantSfuEnvironment,
        deployment_call_settings: DeploymentCallSettings,
    ) -> Result<Self, TenantRoutingError> {
        let resolver = Self {
            multi_tenant: true,
            fallback,
            table: RwLock::new(Arc::new(TenantRoutingTable {
                by_host: HashMap::new(),
                tenants: HashSet::new(),
                auth_providers: HashMap::new(),
                declared_rooms: HashMap::new(),
                sfus: HashMap::new(),
                specs: HashMap::new(),
                call_settings: HashMap::new(),
            })),
            table_generation: tokio::sync::watch::Sender::new(0),
            reload_retry: Mutex::new(None),
            sfu_environment,
            deployment_call_settings,
        };
        let table = resolver.build_table(manifests)?;
        resolver.replace_table(table);
        Ok(resolver)
    }

    /// Like [`Self::multi_tenant`], but a manifest that cannot be used is
    /// left out and returned instead of failing the whole resolver: it
    /// disables only its own tenant ([`Self::build_table_isolated`]).
    pub fn multi_tenant_isolated(
        fallback: ResolvedTenant,
        manifests: &[TenantManifestSpec],
    ) -> (Self, Vec<RejectedTenant>) {
        Self::multi_tenant_isolated_in(
            fallback,
            manifests,
            TenantSfuEnvironment::new(None),
            DeploymentCallSettings::default(),
        )
    }

    /// [`Self::multi_tenant_isolated`] building dedicated SFUs in
    /// `sfu_environment` and resolving call settings against
    /// `deployment_call_settings`.
    pub fn multi_tenant_isolated_in(
        fallback: ResolvedTenant,
        manifests: &[TenantManifestSpec],
        sfu_environment: TenantSfuEnvironment,
        deployment_call_settings: DeploymentCallSettings,
    ) -> (Self, Vec<RejectedTenant>) {
        let resolver = Self {
            multi_tenant: true,
            fallback,
            table: RwLock::new(Arc::new(TenantRoutingTable {
                by_host: HashMap::new(),
                tenants: HashSet::new(),
                auth_providers: HashMap::new(),
                declared_rooms: HashMap::new(),
                sfus: HashMap::new(),
                specs: HashMap::new(),
                call_settings: HashMap::new(),
            })),
            table_generation: tokio::sync::watch::Sender::new(0),
            reload_retry: Mutex::new(None),
            sfu_environment,
            deployment_call_settings,
        };
        let (table, rejected) = resolver.build_table_isolated(manifests);
        resolver.replace_table(table);
        (resolver, rejected)
    }

    /// Bind where dedicated SFUs report teardowns they could not run (the
    /// durable teardown outbox), as the shared SFU's is.
    pub fn bind_teardown_outbox(&self, sink: waddle_sfu::TeardownOutbox) {
        self.sfu_environment.bind_teardown_outbox(sink);
    }

    pub(crate) fn build_retained_sfu(
        &self,
        config: waddle_sfu::SfuConfig,
        scope: Option<waddle_sfu::CallTenantScope>,
        previous: Option<&Arc<DedicatedSfu>>,
    ) -> Result<Arc<DedicatedSfu>, crate::server::tenant_sfu::InvalidTenantSfu> {
        build_dedicated_sfu(&self.sfu_environment, config, scope, previous)
    }

    /// Activate a staged rotation on a retained service only while the
    /// routing snapshot that authorized it is still current. Holding this
    /// read guard also orders the activation against table publication.
    pub(crate) fn activate_retained_sfu(
        &self,
        expected: &Arc<TenantRoutingTable>,
        provider: &DedicatedSfu,
    ) -> Result<bool, TenantHostError> {
        let guard = self
            .table
            .read()
            .map_err(|_| TenantHostError::InternalUnavailable)?;
        if !Arc::ptr_eq(&guard, expected) {
            return Ok(false);
        }
        if let Err(error) = self
            .sfu_environment
            .reserve_signers(std::iter::once(provider))
        {
            warn!(%error, "refusing conflicting recovered SFU");
            return Ok(false);
        }
        provider.activate();
        Ok(true)
    }

    pub(crate) fn load_retained_dedicated_sfu(
        &self,
        tenant_id: &TenantId,
        spec: &crate::server::tenancy_bootstrap::TenantSfuSpec,
        previous: Option<&Arc<DedicatedSfu>>,
    ) -> Result<Arc<DedicatedSfu>, crate::server::tenant_sfu::InvalidTenantSfu> {
        let config = sfu_config_from_spec(&self.sfu_environment, tenant_id, spec)?;
        let tenant = self.active_tenant(tenant_id).ok_or_else(|| {
            crate::server::tenant_sfu::InvalidTenantSfu::Build("owning tenant unavailable".into())
        })?;
        let scope = tenant.into_call_scope();
        let provider = build_dedicated_sfu(&self.sfu_environment, config, Some(scope), previous)?;
        if self
            .sfu_environment
            .conflicts(&provider, &self.sfu_environment.reserved_names())
        {
            return Err(crate::server::tenant_sfu::InvalidTenantSfu::DuplicateKey);
        }
        Ok(provider)
    }

    /// The dedicated SFU of `tenant_id`, if its manifest has `calls.sfu`.
    fn dedicated_sfu(&self, tenant_id: &TenantId) -> Option<Arc<waddle_sfu::TenantSfu>> {
        let table = self.snapshot().ok()?;
        table
            .sfus
            .get(tenant_id)
            .map(|dedicated| Arc::clone(&dedicated.sfu))
    }

    pub fn is_multi_tenant(&self) -> bool {
        self.multi_tenant
    }

    pub fn fallback_tenant(&self) -> ResolvedTenant {
        self.fallback.clone()
    }

    /// The deployment's default tenant as the current routing table
    /// describes it: [`Self::fallback_tenant`] with the administrators,
    /// quotas and calls policy of the manifest that names it, when one does.
    pub fn default_tenant(&self) -> ResolvedTenant {
        match self.snapshot() {
            Ok(table) => table.fallback_with_manifest(&self.fallback),
            Err(_) => self.fallback.clone(),
        }
    }

    /// Return the current immutable routing snapshot.
    pub fn snapshot(&self) -> Result<Arc<TenantRoutingTable>, TenantHostError> {
        self.table
            .read()
            .map(|guard| Arc::clone(&guard))
            .map_err(|_| TenantHostError::InternalUnavailable)
    }

    /// Apply short, synchronous observations only if their routing snapshot
    /// is still published. Credential rotations also replace the table.
    /// The callback must not consult the resolver again.
    pub(crate) fn with_current_table(
        &self,
        expected: &Arc<TenantRoutingTable>,
        apply: impl FnOnce(),
    ) -> bool {
        let Ok(current) = self.table.read() else {
            return false;
        };
        if !Arc::ptr_eq(&current, expected) {
            return false;
        }
        apply();
        true
    }

    /// Atomically replace the active routing table.
    pub fn replace_table(&self, next: TenantRoutingTable) {
        self.publish_table(next, None);
    }

    /// Publish a candidate derived from an accepted snapshot only if that
    /// snapshot still serves. In particular a credential-only scan cannot
    /// restore a tenant removed by a concurrent manifest publication.
    fn publish_table(
        &self,
        next: TenantRoutingTable,
        expected: Option<&Arc<TenantRoutingTable>>,
    ) -> bool {
        if let Ok(mut guard) = self.table.write() {
            if expected.is_some_and(|expected| !Arc::ptr_eq(&guard, expected)) {
                return false;
            }
            // SFU key rotation is prepared while candidates are validated,
            // but the serving provider is changed only once this table is
            // actually accepted for publication.
            if let Err(error) = self
                .sfu_environment
                .reserve_signers(next.sfus.values().map(Arc::as_ref))
            {
                warn!(%error, "SFU issuer ownership changed before publication; keeping the current table");
                return false;
            }
            for sfu in next.sfus.values() {
                sfu.activate();
            }
            *guard = Arc::new(next);
        } else {
            error!("TenantHostResolver lock poisoned; refusing to recover poisoned state");
            return false;
        }
        self.publish_served_tenants();
        self.table_generation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        true
    }

    /// The rooms `tenant_id` declares in the active routing table, or the
    /// built-in rooms when it declares none (always in a single-tenant
    /// deployment).
    pub fn declared_rooms(&self, tenant_id: &TenantId) -> Arc<DeclaredRooms> {
        self.snapshot().map_or_else(
            |_| DeclaredRooms::builtin(),
            |table| table.declared_rooms(tenant_id),
        )
    }

    /// Notified each time [`Self::replace_table`] publishes a routing table.
    pub fn subscribe_table_updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.table_generation.subscribe()
    }

    /// Every active tenant once, ordered by tenant id: the default tenant
    /// as [`Self::fallback`] describes it unless a manifest names its hosts.
    /// A single-tenant server hosts the default tenant only.
    pub fn active_tenants(&self) -> Vec<ResolvedTenant> {
        if !self.multi_tenant {
            return vec![self.fallback.clone()];
        }
        match self.snapshot() {
            Ok(table) => table.served_tenants(&self.fallback),
            Err(_) => vec![self.fallback.clone()],
        }
    }

    /// The active tenant `tenant_id`, as it is served now, or `None` when no
    /// active tenant has that identity. A single-tenant deployment serves
    /// the default tenant only.
    pub fn active_tenant(&self, tenant_id: &TenantId) -> Option<ResolvedTenant> {
        self.find_active_tenant(|tenant| tenant.tenant_id == *tenant_id)
            .filter(|tenant| tenant.tenant_id == *tenant_id)
    }

    /// The active tenant whose accounts live at `domain`, its XMPP account
    /// domain. A single-tenant deployment serves one tenant, the default.
    pub fn tenant_for_account_domain(&self, domain: &str) -> Option<ResolvedTenant> {
        self.find_active_tenant(|tenant| tenant.xmpp_domain.as_str() == domain)
    }

    /// The active tenant `jid` is at: the tenant whose account domain, or one
    /// of whose service domains (`muc.`, `spaces.`, `upload.`, `community.`,
    /// `extensions.`, `push.`), is the address's domain. A single-tenant
    /// deployment serves one tenant, the default.
    pub fn tenant_for_jid(&self, jid: &BareJid) -> Option<ResolvedTenant> {
        self.find_active_tenant(|tenant| tenant.serves_address(jid))
    }

    /// The first active tenant `matches` accepts, the default tenant (as
    /// [`Self::fallback`] describes it) tried first. A single-tenant
    /// deployment serves the default tenant only, whatever `matches` says:
    /// every address it serves is the default tenant's.
    fn find_active_tenant(
        &self,
        matches: impl Fn(&ResolvedTenant) -> bool,
    ) -> Option<ResolvedTenant> {
        if !self.multi_tenant {
            return Some(self.fallback.clone());
        }
        if matches(&self.fallback) {
            return Some(match self.snapshot() {
                Ok(table) => table.fallback_with_manifest(&self.fallback),
                Err(_) => self.fallback.clone(),
            });
        }
        let table = self.snapshot().ok()?;
        table
            .by_host
            .values()
            .find(|tenant| matches(tenant))
            .cloned()
    }

    /// The active tenant running the MUC service `muc_domain`. A
    /// single-tenant deployment serves one tenant, the default.
    pub fn tenant_for_muc_domain(&self, muc_domain: &str) -> Option<ResolvedTenant> {
        self.find_active_tenant(|tenant| tenant.muc_domain.as_str() == muc_domain)
    }

    /// The active tenant running the Spaces service `spaces_jid`. A
    /// single-tenant deployment serves one tenant, the default.
    pub fn tenant_for_spaces_service(&self, spaces_jid: &BareJid) -> Option<ResolvedTenant> {
        self.find_active_tenant(|tenant| tenant.spaces_jid == *spaces_jid)
    }

    /// The manifest of the active tenant `tenant_id`, or `None` when its
    /// manifest was not accepted into the routing table (the default tenant
    /// has none unless a manifest names it).
    pub fn manifest_of(&self, tenant_id: &TenantId) -> Option<TenantManifestSpec> {
        self.snapshot().ok()?.spec_of(tenant_id).cloned()
    }

    /// The call settings in force for the active tenant `tenant_id`: its
    /// manifest's value for each, else the deployment's. This is the one
    /// place a feature reads a tenant's call settings.
    ///
    /// `None` when no active tenant has that identity, the routing table
    /// cannot be read, or the tenant's `calls` block is refused and its calls
    /// are off; a caller then leaves the tenant's data alone. The answer
    /// comes from one routing table, so a reload cannot make a tenant that
    /// sets its own value look like one that sets none.
    pub fn call_settings(&self, tenant_id: &TenantId) -> Option<TenantCallSettings> {
        let is_default = *tenant_id == self.fallback.tenant_id;
        let defaults = || self.deployment_call_settings.defaults().clone();
        if !self.multi_tenant {
            return is_default.then(defaults);
        }
        let table = self.snapshot().ok()?;
        match table.call_settings.get(tenant_id) {
            Some(settings) => Some(settings.clone()),
            // Only the default tenant is served without a manifest.
            None => (is_default && table.spec_of(tenant_id).is_none()).then(defaults),
        }
    }

    /// The key of `tenant`, the state it owns is kept under.
    pub(crate) fn tenant_key(&self, tenant: &ResolvedTenant) -> TenantKey {
        TenantKey::new(tenant, tenant.tenant_id == self.fallback.tenant_id)
    }

    /// Whether a browser on `origin_header` may make credentialed requests
    /// to the tenant this request is addressed to: that tenant's own origin
    /// or one of its `corsOrigins`. Another tenant's web origins never count.
    pub fn allows_request_origin(
        &self,
        headers: &HeaderMap,
        uri: &Uri,
        origin_header: &str,
    ) -> bool {
        let Ok(origin) = Url::parse(origin_header.trim()).map(|url| url.origin()) else {
            return false;
        };
        self.resolve_request(headers, uri)
            .is_ok_and(|tenant| tenant.allows_origin(&origin))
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

    /// Build a new [`TenantRoutingTable`] from loaded manifests, all or
    /// nothing: the first manifest [`Self::build_table_isolated`] would leave
    /// out is returned as the error. For validating a set of manifests that
    /// must all be usable; the server itself uses the isolated build.
    pub fn build_table(
        &self,
        manifests: &[TenantManifestSpec],
    ) -> Result<TenantRoutingTable, TenantRoutingError> {
        let (table, rejected) = self.build_table_isolated(manifests);
        match rejected.into_iter().next() {
            Some(rejected) => Err(rejected.error),
            None => Ok(table),
        }
    }

    /// Build a new [`TenantRoutingTable`] from loaded manifests, validating
    /// each manifest on its own. A manifest that is invalid, is one of
    /// several for the same tenant, or loses a hostname is left out and
    /// returned; it disables only the tenant it declares.
    ///
    /// Signing names already held by a provider are reserved for it. If
    /// multiple new tenants claim a name, all claimants are refused.
    /// Hostname resolution depends only on the set of manifests, never on
    /// their order or what is serving now. A hostname claimed by one tenant
    /// goes to it. A hostname claimed by several goes to the default
    /// tenant when it is the default tenant's id or base-URL host, else to
    /// the tenant whose id it is, else to none of them: every claimant
    /// loses that hostname, and a tenant left with no hostname is left out.
    /// A tenant declared by several manifests is left out entirely, since
    /// no one of them can be trusted over the others.
    pub fn build_table_isolated(
        &self,
        manifests: &[TenantManifestSpec],
    ) -> (TenantRoutingTable, Vec<RejectedTenant>) {
        let mut rejected: Vec<RejectedTenant> = Vec::new();
        let mut resolved: Vec<ResolvedManifest> = Vec::new();
        for spec in manifests {
            match self.resolve_manifest(spec) {
                Ok(manifest) => resolved.push(manifest),
                Err(error) => rejected.push(RejectedTenant {
                    tenant_id: spec.tenant_id.clone(),
                    error,
                    disabled: true,
                }),
            }
        }

        let mut per_tenant: HashMap<&TenantId, usize> = HashMap::new();
        for manifest in &resolved {
            *per_tenant.entry(&manifest.tenant_id).or_default() += 1;
        }
        let duplicated: HashSet<TenantId> = per_tenant
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(tenant_id, _)| tenant_id.clone())
            .collect();
        // The current route wins over a newcomer, independently of file order.
        // Do not let a new manifest borrow the identity of a draining SFU.
        let reserved = self.sfu_environment.reserved_names();
        let mut signing_claims = HashMap::new();
        for manifest in &resolved {
            if let Some(sfu) = &manifest.sfu {
                for name in sfu.signing_names() {
                    *signing_claims.entry(name.to_owned()).or_insert(0usize) += 1;
                }
            }
        }
        resolved.retain(|manifest| {
            let Some(provider) = &manifest.sfu else {
                return true;
            };
            let duplicate = self.sfu_environment.conflicts(provider, &reserved)
                || provider.signing_names().any(|name| {
                    !reserved.contains_key(name)
                        && signing_claims.get(name).is_some_and(|count| *count > 1)
                });
            if duplicate {
                rejected.push(RejectedTenant {
                    tenant_id: manifest.tenant_id.to_string(),
                    error: TenantRoutingError::InvalidCalls {
                        tenant_id: manifest.tenant_id.to_string(),
                        source: crate::server::tenant_sfu::InvalidTenantSfu::DuplicateKey.into(),
                    },
                    disabled: true,
                });
            }
            !duplicate
        });
        let tenant_ids: HashSet<TenantId> = resolved
            .iter()
            .map(|manifest| manifest.tenant_id.clone())
            .collect();

        let mut claims: HashMap<String, Vec<TenantId>> = HashMap::new();
        for manifest in resolved
            .iter()
            .filter(|manifest| !duplicated.contains(&manifest.tenant_id))
        {
            for (host, _) in &manifest.hosts {
                claims
                    .entry(host.clone())
                    .or_default()
                    .push(manifest.tenant_id.clone());
            }
        }
        let owner_of = |host: &str, claimants: &[TenantId]| -> Option<TenantId> {
            if host == self.fallback.canonical_host
                || host == self.fallback.tenant_id.as_str()
                || host == self.fallback.xmpp_domain.as_str()
            {
                return Some(self.fallback.tenant_id.clone());
            }
            if let Some(owner) = tenant_ids.iter().find(|id| id.as_str() == host) {
                return Some(owner.clone());
            }
            match claimants {
                [only] => Some(only.clone()),
                _ => None,
            }
        };

        let mut by_host: HashMap<String, ResolvedTenant> = HashMap::new();
        let mut tenants: HashSet<TenantId> = HashSet::new();
        let mut auth_providers: HashMap<TenantId, Arc<ProviderRegistry>> = HashMap::new();
        let mut declared_rooms: HashMap<TenantId, Arc<DeclaredRooms>> = HashMap::new();
        let mut sfus: HashMap<TenantId, Arc<DedicatedSfu>> = HashMap::new();
        let mut specs: HashMap<TenantId, TenantManifestSpec> = HashMap::new();
        let mut call_settings: HashMap<TenantId, TenantCallSettings> = HashMap::new();

        for mut manifest in resolved {
            if duplicated.contains(&manifest.tenant_id) {
                rejected.push(RejectedTenant {
                    tenant_id: manifest.tenant_id.to_string(),
                    error: TenantRoutingError::DuplicateTenant {
                        tenant_id: manifest.tenant_id.to_string(),
                    },
                    disabled: true,
                });
                continue;
            }
            // A tenant loses only the hostnames it does not own; it is
            // disabled when none is left.
            let mut lost: Vec<TenantRoutingError> = Vec::new();
            manifest.hosts.retain(|(host, _)| {
                let claimants = claims.get(host).map_or(&[][..], Vec::as_slice);
                let error = match owner_of(host, claimants) {
                    Some(owner) if owner == manifest.tenant_id => return true,
                    Some(owner) => TenantRoutingError::HostnameOfOtherTenant {
                        hostname: host.clone(),
                        tenant_id: manifest.tenant_id.clone(),
                        owner,
                    },
                    None => match claimants.iter().find(|other| **other != manifest.tenant_id) {
                        Some(other) => TenantRoutingError::DuplicateHostname {
                            hostname: host.clone(),
                            existing_tenant: other.clone(),
                            conflicting_tenant: manifest.tenant_id.clone(),
                        },
                        None => return true,
                    },
                };
                lost.push(error);
                false
            });
            let disabled = manifest.hosts.is_empty();
            for error in lost {
                rejected.push(RejectedTenant {
                    tenant_id: manifest.tenant_id.to_string(),
                    error,
                    disabled,
                });
            }
            if disabled {
                continue;
            }
            for (host, tenant) in manifest.hosts {
                by_host.insert(host, tenant);
            }
            if let Some(providers) = manifest.auth_providers {
                auth_providers.insert(manifest.tenant_id.clone(), providers);
            }
            if let Some(rooms) = manifest.declared_rooms {
                declared_rooms.insert(manifest.tenant_id.clone(), rooms);
            }
            if let Some(sfu) = manifest.sfu {
                sfus.insert(manifest.tenant_id.clone(), sfu);
            }
            match manifest.call_settings {
                Ok(settings) => {
                    call_settings.insert(manifest.tenant_id.clone(), settings);
                }
                Err(source) => rejected.push(RejectedTenant {
                    tenant_id: manifest.tenant_id.to_string(),
                    error: TenantRoutingError::InvalidCalls {
                        tenant_id: manifest.tenant_id.to_string(),
                        source,
                    },
                    disabled: false,
                }),
            }
            specs.insert(manifest.tenant_id.clone(), manifest.spec);
            tenants.insert(manifest.tenant_id);
        }

        // Always keep the configured default tenant's fallback host (e.g.
        // `next.apps.waddle.chat`) routable if no other tenant claimed it.
        tenants.insert(self.fallback.tenant_id.clone());
        if !by_host.contains_key(&self.fallback.canonical_host) {
            by_host.insert(self.fallback.canonical_host.clone(), self.fallback.clone());
        }

        (
            TenantRoutingTable {
                by_host,
                tenants,
                auth_providers,
                declared_rooms,
                sfus,
                specs,
                call_settings,
            },
            rejected,
        )
    }

    /// The first rejection of the default tenant's own manifest, if any: the
    /// server cannot run without it.
    pub fn default_tenant_rejection<'a>(
        &self,
        rejected: &'a [RejectedTenant],
    ) -> Option<&'a RejectedTenant> {
        rejected.iter().find(|rejection| {
            rejection.disabled && rejection.tenant_id == self.fallback.tenant_id.as_str()
        })
    }

    /// Whether the default tenant's own manifest file was rejected.
    pub fn default_tenant_file_rejection<'a>(
        &self,
        files: &'a [RejectedManifestFile],
    ) -> Option<&'a RejectedManifestFile> {
        files
            .iter()
            .find(|file| file.tenant_hint == self.fallback.tenant_id.as_str())
    }

    /// Validate one manifest on its own.
    fn resolve_manifest(
        &self,
        spec: &TenantManifestSpec,
    ) -> Result<ResolvedManifest, TenantRoutingError> {
        let tenant_id = TenantId::parse(&spec.tenant_id).map_err(|err| {
            TenantRoutingError::InvalidTenantId {
                tenant_id: spec.tenant_id.clone(),
                reason: err.to_string(),
            }
        })?;
        let xmpp_domain = DomainPart::from_str(tenant_id.as_str()).map_err(|err| {
            TenantRoutingError::InvalidTenantId {
                tenant_id: spec.tenant_id.clone(),
                reason: err.to_string(),
            }
        })?;
        let (muc_domain, spaces_jid) =
            if tenant_id == self.fallback.tenant_id {
                (
                    self.fallback.muc_domain.clone(),
                    self.fallback.spaces_jid.clone(),
                )
            } else {
                let muc = DomainPart::from_str(&format!("muc.{}", tenant_id.as_str())).map_err(
                    |err| TenantRoutingError::InvalidTenantId {
                        tenant_id: spec.tenant_id.clone(),
                        reason: format!("invalid derived muc domain: {err}"),
                    },
                )?;
                let spaces = BareJid::from_str(&format!("spaces.{}", tenant_id.as_str())).map_err(
                    |err| TenantRoutingError::InvalidTenantId {
                        tenant_id: spec.tenant_id.clone(),
                        reason: format!("invalid derived spaces JID: {err}"),
                    },
                )?;
                (muc, spaces)
            };

        let admins = TenantAdmins::parse(&xmpp_domain, &spec.admins).map_err(|source| {
            TenantRoutingError::InvalidAdmins {
                tenant_id: spec.tenant_id.clone(),
                source,
            }
        })?;

        let raw_hosts: Vec<&str> = if spec.hostnames.is_empty() {
            vec![tenant_id.as_str()]
        } else {
            spec.hostnames.iter().map(String::as_str).collect()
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

        let display_name = server_display_name(spec.display_name.as_deref());

        let gif_proxy_origin = spec
            .gif_proxy_origin
            .as_deref()
            .map(|entry| {
                crate::auth::redirect::parse_trusted_origin(entry.trim()).map_err(|err| {
                    TenantRoutingError::InvalidGifProxyOrigin {
                        tenant_id: spec.tenant_id.clone(),
                        reason: err.to_string(),
                    }
                })
            })
            .transpose()?;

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

        trusted_homes_of(spec, &xmpp_domain, &muc_domain, &spaces_jid)?;

        let declared_rooms = match &spec.rooms {
            Some(rooms) => Some(Arc::new(DeclaredRooms::from_specs(rooms).map_err(
                |reason| TenantRoutingError::InvalidRooms {
                    tenant_id: spec.tenant_id.clone(),
                    reason,
                },
            )?)),
            None => None,
        };

        let identity_only = declared_rooms
            .as_ref()
            .is_some_and(|rooms| rooms.is_empty());
        let quotas = TenantQuotas::from_spec(spec.quotas.as_ref());
        // A setting out of range turns off this tenant's calls and nothing
        // else of the tenant.
        let (calls, call_settings) =
            match calls_policy_from_spec(spec.calls.as_ref()).and_then(|calls| {
                Ok((
                    calls,
                    self.deployment_call_settings.resolve(spec.calls.as_ref())?,
                ))
            }) {
                Ok((calls, settings)) => (calls, Ok(settings)),
                Err(refusal) => (CALLS_OFF, Err(refusal)),
            };
        let sfu = self
            .dedicated_sfu_of(
                &tenant_id,
                spec,
                waddle_sfu::CallTenantScope::new(
                    xmpp_domain.clone(),
                    (!identity_only).then(|| muc_domain.clone()),
                ),
            )
            .map_err(|source| TenantRoutingError::InvalidCalls {
                tenant_id: spec.tenant_id.clone(),
                source: source.into(),
            })?;

        let mut hosts: Vec<(String, ResolvedTenant)> = Vec::new();
        for raw_host in raw_hosts {
            let canonical_host = normalize_manifest_hostname(raw_host).map_err(|reason| {
                TenantRoutingError::InvalidHostname {
                    tenant_id: spec.tenant_id.clone(),
                    hostname: raw_host.to_owned(),
                    reason,
                }
            })?;
            if hosts.iter().any(|(host, _)| *host == canonical_host) {
                continue;
            }
            let (public_base_url, public_ws_url) =
                build_tenant_urls(&canonical_host, &self.fallback);
            hosts.push((
                canonical_host.clone(),
                ResolvedTenant {
                    tenant_id: tenant_id.clone(),
                    canonical_host,
                    public_base_url,
                    public_ws_url,
                    xmpp_domain: xmpp_domain.clone(),
                    muc_domain: muc_domain.clone(),
                    spaces_jid: spaces_jid.clone(),
                    admins: admins.clone(),
                    cors_origins: cors_origins.clone(),
                    gif_proxy_origin: gif_proxy_origin.clone(),
                    display_name: display_name.clone(),
                    quotas,
                    calls,
                    identity_only,
                },
            ));
        }

        Ok(ResolvedManifest {
            spec: spec.clone(),
            tenant_id,
            hosts,
            auth_providers,
            declared_rooms,
            sfu,
            call_settings,
        })
    }

    /// The dedicated SFU `spec`'s `calls.sfu` describes, keeping the one this
    /// tenant already runs when its configuration is unchanged.
    fn dedicated_sfu_of(
        &self,
        tenant_id: &TenantId,
        spec: &TenantManifestSpec,
        scope: waddle_sfu::CallTenantScope,
    ) -> Result<Option<Arc<DedicatedSfu>>, crate::server::tenant_sfu::InvalidTenantSfu> {
        let Some(sfu_spec) = spec.calls.as_ref().and_then(|calls| calls.sfu.as_ref()) else {
            return Ok(None);
        };
        let config = sfu_config_from_spec(&self.sfu_environment, tenant_id, sfu_spec)?;
        let serving = self.snapshot().ok();
        let previous = serving.as_ref().and_then(|table| table.sfus.get(tenant_id));
        build_dedicated_sfu(&self.sfu_environment, config, Some(scope), previous).map(Some)
    }
}

/// Co-hosted tenants: the tenants one server process hosts.
///
/// To a tenant, every other tenant of its process is a remote server: its
/// accounts reach the other tenant's server domain, Spaces service and
/// rooms as remote principals do over S2S, which runs in open admission
/// mode and so needs no list of peers. See
/// `server::routes::websocket::co_hosted`.
impl TenantHostResolver {
    /// Whether `a` and `b` are distinct active tenants of this
    /// multi-tenant server.
    pub fn co_hosted(&self, a: &TenantId, b: &TenantId) -> bool {
        if !self.multi_tenant || a == b {
            return false;
        }
        let Ok(table) = self.snapshot() else {
            return false;
        };
        table.tenants.contains(a) && table.tenants.contains(b)
    }

    /// The active tenants of this process other than `tenant`: those whose
    /// accounts reach `tenant` as remote principals.
    pub fn co_hosted_tenants_of(&self, tenant: &TenantId) -> Vec<ResolvedTenant> {
        if !self.multi_tenant {
            return Vec::new();
        }
        self.active_tenants()
            .into_iter()
            .filter(|other| self.co_hosted(tenant, &other.tenant_id))
            .collect()
    }

    /// Whether `account` is a visitor to `host`: an account address of
    /// another tenant of this process. Its domain decides; the other
    /// tenant's accounts are not `host`'s to read (ADR-0021), so this does
    /// not tell whether the account exists.
    pub fn is_visitor(&self, host: &TenantId, account: &BareJid) -> bool {
        account.node().is_some()
            && self
                .tenant_for_account_domain(account.domain().as_str())
                .is_some_and(|home| self.co_hosted(host, &home.tenant_id))
    }

    /// The tenant that runs the MUC service of `room`, when `account` is a
    /// visitor to it ([`Self::is_visitor`]).
    pub fn host_of_visitor(&self, room: &BareJid, account: &BareJid) -> Option<ResolvedTenant> {
        self.tenant_for_muc_domain(room.domain().as_str())
            .filter(|host| self.is_visitor(&host.tenant_id, account))
    }

    /// Whether `host` lets visitors in now (`calls.visitorsEnabled`). No
    /// when its settings cannot be read.
    pub fn lets_visitors_in(&self, host: &TenantId) -> bool {
        self.call_settings(host)
            .is_some_and(|settings| settings.visitors_enabled)
    }
}

pub use waddle_permissions::TenantTrustedHomes;

impl waddle_permissions::PermissionTenantResolver for TenantHostResolver {
    fn is_multi_tenant(&self) -> bool {
        self.multi_tenant
    }

    fn tenant_id_for_jid(&self, jid: &BareJid) -> Option<TenantId> {
        self.tenant_for_jid(jid).map(|tenant| tenant.tenant_id)
    }

    fn serves_multi_tenant_account_domain(&self, domain: &str) -> bool {
        self.multi_tenant && self.tenant_for_account_domain(domain).is_some()
    }

    fn fallback_tenant_id(&self) -> TenantId {
        self.fallback_tenant().tenant_id
    }

    fn active_tenant_domains(
        &self,
        tenant: &TenantId,
    ) -> Option<waddle_permissions::PermissionTenantDomains> {
        self.active_tenant(tenant)
            .map(|resolved| waddle_permissions::PermissionTenantDomains {
                muc_domain: resolved.muc_domain,
                spaces_jid: resolved.spaces_jid,
            })
    }
}

impl TenantHostResolver {
    /// The trusted homes of the active tenant whose accounts live at
    /// `account_domain`. A domain no active tenant serves has none, in a
    /// multi-tenant server too: it never reads another tenant's list.
    pub fn trusted_homes_of_account_domain(&self, account_domain: &str) -> TenantTrustedHomes {
        // A single-tenant server has one tenant, the default, and no
        // manifest unless it names one.
        if !self.multi_tenant {
            return match self.manifest_of(&self.fallback.tenant_id) {
                Some(spec) => TenantTrustedHomes::Listed(trusted_home_set(&spec)),
                None => TenantTrustedHomes::Snapshot,
            };
        }
        let Some(tenant) = self.tenant_for_account_domain(account_domain) else {
            return TenantTrustedHomes::NoTenant;
        };
        match self.manifest_of(&tenant.tenant_id) {
            Some(spec) => TenantTrustedHomes::Listed(trusted_home_set(&spec)),
            None => TenantTrustedHomes::Snapshot,
        }
    }
}

fn trusted_home_set(spec: &TenantManifestSpec) -> std::collections::BTreeSet<CanonicalDomain> {
    spec.federation
        .trusted_homes
        .iter()
        .filter_map(|raw| CanonicalDomain::parse_canonical(raw).ok())
        .collect()
}

/// The trusted homes `spec` lists: canonical, fully qualified DNS names
/// that name none of the tenant's own domains. The domain of another tenant
/// of the same server may be listed: its accounts stay remote principals of
/// this one, and may then hold a standing in its rooms (ADR-0020 D8).
fn trusted_homes_of(
    spec: &TenantManifestSpec,
    xmpp_domain: &DomainPart,
    muc_domain: &DomainPart,
    spaces_jid: &BareJid,
) -> Result<(), TenantRoutingError> {
    let invalid = |home: &str, reason: &str| TenantRoutingError::InvalidTrustedHome {
        tenant_id: spec.tenant_id.clone(),
        home: home.to_owned(),
        reason: reason.to_owned(),
    };
    for raw in &spec.federation.trusted_homes {
        let home = CanonicalDomain::parse_canonical(raw)
            .map_err(|_| invalid(raw, "not a domain in canonical form"))?;
        if !home.kind().names_federation_peer() {
            return Err(invalid(raw, "not a fully qualified DNS name"));
        }
        let own = [
            xmpp_domain.as_str(),
            muc_domain.as_str(),
            spaces_jid.domain().as_str(),
        ];
        if own.contains(&home.as_str()) {
            return Err(invalid(raw, "a tenant does not trust its own domain"));
        }
    }
    Ok(())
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
    let ws_str = if use_insecure {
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

/// The `http_request` span field the resolved tenant label is recorded on.
const TENANT_SPAN_FIELD: &str = waddle_xmpp::telemetry::attributes::TENANT_KEY;

/// Axum middleware that strictly resolves [`ResolvedTenant`] from the HTTP
/// `Host` header and attaches it to request extensions.
pub async fn resolve_tenant_host(
    State(resolver): State<Arc<TenantHostResolver>>,
    mut request: Request,
    next: Next,
) -> Response {
    match resolver.resolve_request(request.headers(), request.uri()) {
        Ok(resolved) => {
            // The `http_request` span and the request-duration metric carry
            // the bounded tenant label; the account domain and the `Host`
            // string never do.
            let tenant = TenantLabel::of(&resolved.tenant_id);
            tracing::Span::current().record(TENANT_SPAN_FIELD, tenant.value());
            request.extensions_mut().insert(resolved);
            let mut response = next.run(request).await;
            response.extensions_mut().insert(tenant);
            response
        }
        Err(err) => {
            warn!(error = %err, path = %request.uri().path(), "rejected request with invalid or unknown Host");
            tracing::Span::current().record(TENANT_SPAN_FIELD, TenantLabel::UNKNOWN.value());
            let mut response = err.into_response();
            response.extensions_mut().insert(TenantLabel::UNKNOWN);
            response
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
    },
}

/// Longest wait between two retries of a reload pass that left a transient
/// failure behind.
const RELOAD_RETRY_CAP: Duration = Duration::from_secs(300);

impl TenantHostResolver {
    /// Whether a reload pass for a directory whose digest is `digest` has
    /// nothing to do: it is the one already applied, or the retry of a
    /// transient failure is not yet due.
    fn reload_not_due(&self, digest: Option<[u8; 32]>, applied: Option<[u8; 32]>) -> bool {
        let retry = self.reload_retry.lock().map_or(None, |retry| retry.clone());
        match retry {
            Some(retry) => retry.digest == digest && Instant::now() < retry.next_at,
            None => digest == applied,
        }
    }

    /// Secrets can rotate without changing manifest bytes. Read the secret
    /// references of the already accepted manifests, stage valid rotations
    /// for the same endpoint, and preserve every other tenant unchanged.
    /// A transient secret-file failure is not an instruction to remove a
    /// serving tenant or select a different provider.
    fn refresh_sfu_credentials(&self) -> TenantsReloadOutcome {
        let Ok(previous) = self.snapshot() else {
            return TenantsReloadOutcome::Unchanged;
        };
        let mut next = (*previous).clone();
        let mut changed = false;
        for (tenant_id, serving) in &previous.sfus {
            let Some(spec) = previous
                .spec_of(tenant_id)
                .and_then(|manifest| manifest.calls.as_ref())
                .and_then(|calls| calls.sfu.as_ref())
            else {
                continue;
            };
            let config = match sfu_config_from_spec(&self.sfu_environment, tenant_id, spec) {
                Ok(config) => config,
                Err(error) => {
                    warn!(%tenant_id, %error, "SFU credential refresh failed; keeping the accepted credentials");
                    continue;
                }
            };
            // The already accepted manifest cannot request a provider change.
            if &config.ws_url != serving.sfu.endpoint() || serving.runs(&config) {
                continue;
            }
            match build_dedicated_sfu(
                &self.sfu_environment,
                config,
                serving.tenant_scope.clone(),
                Some(serving),
            ) {
                Ok(rotated) => {
                    next.sfus.insert(tenant_id.clone(), rotated);
                    changed = true;
                }
                Err(error) => {
                    warn!(%tenant_id, %error, "SFU credential rotation could not be prepared; keeping the accepted credentials");
                }
            }
        }
        let outcome = TenantsReloadOutcome::Reloaded {
            host_count: next.host_count(),
            tenant_count: next.tenant_ids().len(),
        };
        if changed && self.publish_table(next, Some(&previous)) {
            outcome
        } else {
            TenantsReloadOutcome::Unchanged
        }
    }

    /// Treat the directory whose digest is `digest` as not yet applied:
    /// the reloader retries it with a growing delay.
    pub(crate) fn note_reload_failure(&self, digest: Option<[u8; 32]>) {
        if let Ok(mut retry) = self.reload_retry.lock() {
            let attempts = retry
                .as_ref()
                .filter(|previous| previous.digest == digest)
                .map_or(0, |previous| previous.attempts)
                .saturating_add(1);
            let delay = TENANTS_DIR_RELOAD_INTERVAL
                .saturating_mul(1 << attempts.min(16))
                .min(RELOAD_RETRY_CAP);
            *retry = Some(ReloadRetry {
                digest,
                attempts,
                next_at: Instant::now() + delay,
            });
        }
    }

    fn clear_reload_retry(&self) {
        if let Ok(mut retry) = self.reload_retry.lock() {
            *retry = None;
        }
    }

    /// Whether a reload pass is waiting out the backoff after a transient
    /// failure (an unreadable manifest, a tenant that would not provision).
    pub fn reload_retry_pending(&self) -> bool {
        self.reload_retry.lock().is_ok_and(|retry| retry.is_some())
    }

    /// Make the next reload pass retry now instead of waiting out the
    /// backoff.
    pub fn expire_reload_backoff(&self) {
        if let Ok(mut retry) = self.reload_retry.lock() {
            if let Some(retry) = retry.as_mut() {
                retry.next_at = Instant::now();
            }
        }
    }
}

/// Provisions and releases a tenant's storage as the routing table gains and
/// loses tenants.
#[async_trait::async_trait]
pub trait TenantStorageProvisioner: Send + Sync {
    /// Make `tenant`'s storage ready before the routing table that serves it
    /// is published; idempotent.
    async fn ensure_tenant(&self, tenant: &ResolvedTenant) -> anyhow::Result<()>;
    /// Release the storage of a tenant no longer served. Never deletes data.
    async fn evict_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<()>;
    /// Stop `request`'s tenant and delete its data. Called only for a tenant
    /// the operator marked for purge that has no manifest in the snapshot and
    /// is not served. A provisioner that cannot purge refuses, so data stays.
    async fn purge_tenant(
        &self,
        _request: &TenantPurgeRequest,
    ) -> anyhow::Result<TenantPurgeResult> {
        Err(anyhow::anyhow!(
            "this storage provisioner cannot purge tenant data"
        ))
    }
}

#[async_trait::async_trait]
impl<T: TenantStorageProvisioner + ?Sized> TenantStorageProvisioner for Arc<T> {
    async fn ensure_tenant(&self, tenant: &ResolvedTenant) -> anyhow::Result<()> {
        (**self).ensure_tenant(tenant).await
    }

    async fn evict_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<()> {
        (**self).evict_tenant(tenant_id).await
    }

    async fn purge_tenant(
        &self,
        request: &TenantPurgeRequest,
    ) -> anyhow::Result<TenantPurgeResult> {
        (**self).purge_tenant(request).await
    }
}

/// Register `spec`'s OpenFGA store reference.
fn register_store_refs(
    spec: &TenantManifestSpec,
    permission_backend: Option<&Arc<dyn PermissionBackend>>,
) -> anyhow::Result<()> {
    if let Some(backend) = permission_backend {
        for store_ref in extract_openfga_store_refs(std::slice::from_ref(spec))? {
            backend
                .register_tenant_store_ref(store_ref)
                .map_err(|err| anyhow::anyhow!("failed to register OpenFGA store ref: {err}"))?;
        }
    }
    Ok(())
}

/// Register `spec`'s OpenFGA store reference and provision the store of
/// `tenant`, as `spec` routes it.
async fn provision_manifest_tenant(
    spec: &TenantManifestSpec,
    tenant: &ResolvedTenant,
    tenant_storage: Option<&dyn TenantStorageProvisioner>,
    permission_backend: Option<&Arc<dyn PermissionBackend>>,
) -> anyhow::Result<()> {
    register_store_refs(spec, permission_backend)?;
    if let Some(storage) = tenant_storage {
        storage
            .ensure_tenant(tenant)
            .await
            .map_err(|err| anyhow::anyhow!("failed to ensure tenant store: {err}"))?;
    }
    Ok(())
}

/// Act on the purge requests of one directory snapshot after its routing table
/// is live. Returns whether a failure remains to be retried.
///
/// A request runs only for a tenant that has no manifest of any kind in the
/// snapshot (valid, rejected or unreadable), is not the default tenant and is
/// not in the published table. Everything else is left alone and counted
/// `skipped_live`; a tenant missing from the snapshot without a request is
/// never touched.
async fn apply_purge_requests(
    set: &ManifestSet,
    next_tenants: &HashSet<TenantId>,
    default_id: &TenantId,
    storage: Option<&dyn TenantStorageProvisioner>,
) -> bool {
    let mut transient = false;
    for request in &set.purge_requests {
        let tenant_id = &request.tenant_id;
        let live = tenant_id == default_id
            || next_tenants.contains(tenant_id)
            || set
                .manifests
                .iter()
                .any(|manifest| manifest.tenant_id == tenant_id.as_str())
            || set.rejected_files_of(tenant_id).next().is_some();
        if live {
            warn!(%tenant_id, tenant_uid = %request.tenant_uid, "purge request ignored: the tenant has a manifest or is the default tenant");
            add_tenant_purge_request(TenantPurgeOutcome::SkippedLive);
            continue;
        }
        let Some(storage) = storage else {
            warn!(%tenant_id, "purge request ignored: this server has no tenant storage to purge");
            add_tenant_purge_request(TenantPurgeOutcome::Rejected);
            continue;
        };
        match storage.purge_tenant(request).await {
            Ok(TenantPurgeResult::Purged(record)) => {
                info!(
                    %tenant_id,
                    tenant_uid = %record.tenant_uid,
                    database_files_removed = record.database_files_removed,
                    blobs_removed = record.blobs_removed,
                    purged = ?record.purged,
                    broker_envelopes_removed = record.broker_envelopes_removed,
                    "purged tenant data"
                );
                add_tenant_purge_request(TenantPurgeOutcome::Purged);
            }
            Ok(TenantPurgeResult::AlreadyPurged) => {
                info!(%tenant_id, tenant_uid = %request.tenant_uid, "tenant data was already purged");
                add_tenant_purge_request(TenantPurgeOutcome::AlreadyPurged);
            }
            Err(err) => {
                warn!(%tenant_id, tenant_uid = %request.tenant_uid, error = %format!("{err:#}"), "failed to purge tenant data; it is retried");
                add_tenant_purge_request(TenantPurgeOutcome::Failed);
                transient = true;
            }
        }
    }
    transient
}

/// Perform a single hot-reload pass of `tenants_dir`.
///
/// Ordering invariant:
/// 1. Read every manifest on its own and build the new
///    [`TenantRoutingTable`] ([`TenantHostResolver::build_table_isolated`]).
///    A manifest that is unreadable, malformed, invalid, repeated or loses
///    a hostname disables only its own tenant (logged and counted as
///    `xmpp.tenancy.manifest.rejected`). The default tenant is the
///    exception: if its manifest is unusable nothing is published and the
///    previous table stays active.
/// 2. Register OpenFGA store refs and call `tenant_storage.ensure_tenant`
///    for every tenant **accepted into the table**, and only those, before
///    publishing it. A tenant that cannot be provisioned leaves the table
///    (a tenant that is already serving keeps its previous manifest
///    instead), and the table is rebuilt and the tenants it newly accepts
///    provisioned, until every tenant in it is provisioned. The default
///    tenant must provision; if it does not, nothing is published.
/// 3. Atomically swap the new routing table into `resolver`.
/// 4. Evict (never purge) tenants removed from the prior table.
/// 5. Purge only the tenants the same snapshot carries a `<tenantId>.purge`
///    request for and no manifest (see [`apply_purge_requests`]).
///
/// A transient failure (an unreadable manifest, a tenant that would not
/// provision) leaves the pass unrecorded, so it is retried with a growing
/// delay rather than only when the files change.
pub async fn reconcile_tenants_dir_once(
    tenants_dir: &Path,
    last_digest: &mut Option<[u8; 32]>,
    resolver: &TenantHostResolver,
    tenant_storage: Option<&dyn TenantStorageProvisioner>,
    permission_backend: Option<&Arc<dyn PermissionBackend>>,
) -> anyhow::Result<TenantsReloadOutcome> {
    let mut reloader = TenantsReloader::new(tenants_dir.to_path_buf(), *last_digest);
    let outcome = reloader
        .reconcile(true, resolver, tenant_storage, permission_backend)
        .await;
    *last_digest = reloader.last_digest;
    outcome
}

/// The state a tenants-directory reload carries from one pass to the next, so
/// a pass reads only the manifests that changed and provisions only the
/// tenants whose manifest changed.
#[derive(Debug)]
pub struct TenantsReloader {
    dir: PathBuf,
    last_digest: Option<[u8; 32]>,
    scanner: ManifestScanner,
    /// The digest of the manifest each tenant was last provisioned from.
    provisioned: HashMap<TenantId, [u8; 32]>,
}

impl TenantsReloader {
    pub fn new(dir: PathBuf, applied_digest: Option<[u8; 32]>) -> Self {
        Self {
            dir,
            last_digest: applied_digest,
            scanner: ManifestScanner::default(),
            provisioned: HashMap::new(),
        }
    }

    /// Read the directory once so the first change reads only what it
    /// changed. When it is the directory `applied_digest` names, the tenants
    /// the server booted with are known to be provisioned.
    pub async fn prime(&mut self, resolver: &TenantHostResolver) {
        let scan = match self.scanner.scan(&self.dir, true).await {
            Ok(Some(scan)) => scan,
            Ok(None) => return,
            Err(err) => {
                warn!(%err, dir = %self.dir.display(), "could not read WADDLE_TENANTS_DIR to prime the hot-reloader");
                return;
            }
        };
        if Some(scan.digest) != self.last_digest {
            return;
        }
        let Ok(serving) = resolver.snapshot().map(|table| table.tenant_ids().clone()) else {
            return;
        };
        for (tenant_id, digest) in scan.into_set().spec_digests {
            if let Ok(tenant_id) = TenantId::parse(&tenant_id) {
                if serving.contains(&tenant_id) {
                    self.provisioned.insert(tenant_id, digest);
                }
            }
        }
    }

    /// Perform one reload pass. `full` reads every file again instead of
    /// trusting what the last pass remembers of the unchanged ones.
    pub async fn reconcile(
        &mut self,
        full: bool,
        resolver: &TenantHostResolver,
        tenant_storage: Option<&dyn TenantStorageProvisioner>,
        permission_backend: Option<&Arc<dyn PermissionBackend>>,
    ) -> anyhow::Result<TenantsReloadOutcome> {
        let scan = self.scanner.scan(&self.dir, full).await?;
        let current_digest = scan.as_ref().map(|scan| scan.digest);
        let not_due = resolver.reload_not_due(current_digest, self.last_digest);
        if not_due && !full {
            return Ok(TenantsReloadOutcome::Unchanged);
        }
        let Some(scan) = scan else {
            self.last_digest = None;
            self.provisioned.clear();
            resolver.clear_reload_retry();
            return Ok(TenantsReloadOutcome::Unchanged);
        };
        if not_due {
            // The bytes are unchanged and no manifest retry is due: publish
            // credential updates in isolation, never re-provision tenants.
            return Ok(resolver.refresh_sfu_credentials());
        }
        if full {
            self.provisioned.clear();
        }
        let set = scan.into_set();
        let digest = set.digest;
        match reload_manifest_set(
            &set,
            resolver,
            tenant_storage,
            permission_backend,
            &self.dir,
            &mut self.provisioned,
        )
        .await
        {
            Ok((outcome, transient)) => {
                if transient {
                    resolver.note_reload_failure(Some(digest));
                } else {
                    self.last_digest = Some(digest);
                    resolver.clear_reload_retry();
                }
                Ok(outcome)
            }
            Err(err) => {
                resolver.note_reload_failure(Some(digest));
                Err(err)
            }
        }
    }
}

/// Apply `set` to `resolver`. Returns the outcome and whether a transient
/// failure remains to be retried.
async fn reload_manifest_set(
    set: &ManifestSet,
    resolver: &TenantHostResolver,
    tenant_storage: Option<&dyn TenantStorageProvisioner>,
    permission_backend: Option<&Arc<dyn PermissionBackend>>,
    tenants_dir: &Path,
    provisioned: &mut HashMap<TenantId, [u8; 32]>,
) -> anyhow::Result<(TenantsReloadOutcome, bool)> {
    let default_id = resolver.fallback.tenant_id.clone();
    if let Some(file) = resolver.default_tenant_file_rejection(&set.rejected_files) {
        return Err(anyhow::anyhow!(
            "the default tenant '{default_id}' manifest {} is unusable; retaining previous routing table",
            file.path.display()
        ));
    }
    let previous = resolver.snapshot()?;
    let mut transient = false;
    let mut candidates = set.manifests.clone();
    // An unreadable manifest of a serving tenant is not an instruction to
    // drop it: it keeps its previous manifest until the file reads again.
    for file in set.rejected_files.iter().filter(|file| file.unreadable) {
        transient = true;
        let Ok(tenant_id) = TenantId::parse(&file.tenant_hint) else {
            continue;
        };
        if let Some(spec) = previous.spec_of(&tenant_id) {
            if !candidates
                .iter()
                .any(|candidate| candidate.tenant_id == tenant_id.as_str())
            {
                candidates.push(spec.clone());
            }
        }
    }

    if let Some(storage) = tenant_storage {
        storage.ensure_tenant(&resolver.fallback).await.map_err(|err| {
            anyhow::anyhow!(
                "failed to ensure Turso/OpenFGA store for the default tenant '{default_id}' during reload: {err}"
            )
        })?;
    }

    let mut done: HashSet<TenantId> = HashSet::new();
    let mut carried: HashSet<TenantId> = HashSet::new();
    let (next_table, rejected) = loop {
        let (table, rejected) = resolver.build_table_isolated(&candidates);
        if let Some(rejection) = resolver.default_tenant_rejection(&rejected) {
            return Err(anyhow::anyhow!(
                "the default tenant '{default_id}' manifest is rejected ({}); retaining previous routing table",
                rejection.error
            ));
        }
        let mut failed: Vec<TenantId> = Vec::new();
        for spec in table.accepted_manifests() {
            let Ok(tenant_id) = TenantId::parse(&spec.tenant_id) else {
                continue;
            };
            if done.contains(&tenant_id) {
                continue;
            }
            // A tenant whose manifest is the one it was last provisioned
            // from has nothing to provision.
            let spec_digest = set.spec_digests.get(&spec.tenant_id).copied();
            if spec_digest.is_some() && provisioned.get(&tenant_id) == spec_digest.as_ref() {
                done.insert(tenant_id);
                continue;
            }
            let provisioning = match table.tenant(&tenant_id) {
                Some(tenant) => {
                    provision_manifest_tenant(&spec, tenant, tenant_storage, permission_backend)
                        .await
                }
                None => Err(anyhow::anyhow!(
                    "the routing table does not route the tenant"
                )),
            };
            match provisioning {
                Ok(()) => {
                    if let Some(digest) = spec_digest {
                        provisioned.insert(tenant_id.clone(), digest);
                    }
                    done.insert(tenant_id);
                }
                Err(err) if tenant_id == default_id => {
                    return Err(anyhow::anyhow!(
                        "failed to provision the default tenant '{tenant_id}' during reload: {err}"
                    ));
                }
                Err(err) => {
                    warn!(%tenant_id, %err, "failed to provision tenant during reload");
                    provisioned.remove(&tenant_id);
                    failed.push(tenant_id);
                }
            }
        }
        if failed.is_empty() {
            break (table, rejected);
        }
        transient = true;
        for tenant_id in failed {
            add_tenant_manifest_rejected(TenantManifestRejection::ProvisioningFailed);
            candidates.retain(|candidate| candidate.tenant_id != tenant_id.as_str());
            let Some(spec) = previous.spec_of(&tenant_id) else {
                continue;
            };
            if carried.insert(tenant_id.clone()) {
                // Keep serving the tenant from what it last served with,
                // and put its previous store reference back.
                if let Err(err) = register_store_refs(spec, permission_backend) {
                    warn!(%tenant_id, %err, "failed to restore the previous OpenFGA store ref");
                }
                candidates.push(spec.clone());
                done.insert(tenant_id);
            }
        }
    };
    record_rejections(&rejected);

    let previous_tenants = previous.tenant_ids().clone();
    let next_tenants = next_table.tenant_ids().clone();
    let host_count = next_table.host_count();
    let tenant_count = next_tenants.len();

    resolver.replace_table(next_table);

    for removed in previous_tenants.difference(&next_tenants) {
        provisioned.remove(removed);
    }
    if let Some(storage) = tenant_storage {
        for removed in previous_tenants.difference(&next_tenants) {
            if *removed == resolver.fallback.tenant_id {
                continue;
            }
            if let Err(err) = storage.evict_tenant(removed).await {
                warn!(tenant_id = %removed, %err, "failed to evict removed tenant during hot-reload");
            }
        }
    }

    transient |= apply_purge_requests(set, &next_tenants, &default_id, tenant_storage).await;

    info!(
        host_count,
        tenant_count,
        dir = %tenants_dir.display(),
        "Hot-reloaded tenant routing table from WADDLE_TENANTS_DIR"
    );
    Ok((
        TenantsReloadOutcome::Reloaded {
            host_count,
            tenant_count,
        },
        transient,
    ))
}

/// Timing of the background tenants-directory reloader.
#[derive(Debug, Clone, Copy)]
pub struct TenantsReloaderConfig {
    /// Quiet time after a filesystem event before the directory is read, so a
    /// burst of events (a ConfigMap update rewrites every file) is one pass.
    pub debounce: Duration,
    /// Longest a continuous burst of events may postpone the pass.
    pub max_debounce: Duration,
    /// Poll interval used while no filesystem watcher runs.
    pub poll_interval: Duration,
    /// Interval of the full re-read that backs up missed events.
    pub resync_interval: Duration,
    /// How often a transient failure is checked for being due a retry.
    pub retry_interval: Duration,
}

impl TenantsReloaderConfig {
    pub const fn with_resync(resync_interval: Duration) -> Self {
        Self {
            debounce: Duration::from_millis(250),
            max_debounce: Duration::from_secs(2),
            poll_interval: TENANTS_DIR_RELOAD_INTERVAL,
            resync_interval,
            retry_interval: TENANTS_DIR_RELOAD_INTERVAL,
        }
    }
}

/// Spawn the background `WADDLE_TENANTS_DIR` hot-reloader: event-driven by a
/// filesystem watcher, with a full resync every `resync_interval`, and
/// polling every [`TENANTS_DIR_RELOAD_INTERVAL`] if the watcher cannot run.
pub fn spawn_tenants_dir_reloader(
    tenants_dir: PathBuf,
    initial_digest: Option<[u8; 32]>,
    resolver: Arc<TenantHostResolver>,
    tenant_storage: Option<Arc<dyn TenantStorageProvisioner>>,
    permission_backend: Option<Arc<dyn PermissionBackend>>,
    stop_token: CancellationToken,
    resync_interval: Duration,
) {
    spawn_tenants_dir_reloader_with(
        TenantsReloaderConfig::with_resync(resync_interval),
        tenants_dir,
        initial_digest,
        resolver,
        tenant_storage,
        permission_backend,
        stop_token,
    );
}

/// [`spawn_tenants_dir_reloader`] with explicit timing.
pub fn spawn_tenants_dir_reloader_with(
    config: TenantsReloaderConfig,
    tenants_dir: PathBuf,
    initial_digest: Option<[u8; 32]>,
    resolver: Arc<TenantHostResolver>,
    tenant_storage: Option<Arc<dyn TenantStorageProvisioner>>,
    permission_backend: Option<Arc<dyn PermissionBackend>>,
    stop_token: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut reloader = TenantsReloader::new(tenants_dir.clone(), initial_digest);
        reloader.prime(&resolver).await;
        let mut watcher = start_watcher(&tenants_dir, true);
        let mut resync = tokio::time::interval_at(
            tokio::time::Instant::now() + config.resync_interval,
            config.resync_interval,
        );
        resync.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut timer = tokio::time::interval_at(
            tokio::time::Instant::now() + config.poll_interval.min(config.retry_interval),
            if watcher.is_some() {
                config.retry_interval
            } else {
                config.poll_interval
            },
        );
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // Why a pass runs, and whether it re-reads every file.
            let full = tokio::select! {
                () = stop_token.cancelled() => {
                    info!("Stopping WADDLE_TENANTS_DIR hot-reloader");
                    break;
                }
                signal = next_watch_signal(&mut watcher) => match signal {
                    Some(()) => {
                        if let Some(watch) = watcher.as_mut() {
                            watch.settle(config.debounce, config.max_debounce).await;
                        }
                        false
                    }
                    None => {
                        warn!(dir = %tenants_dir.display(), "WADDLE_TENANTS_DIR watcher stopped; polling instead");
                        watcher = None;
                        timer = tokio::time::interval(config.poll_interval);
                        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        continue;
                    }
                },
                _ = resync.tick() => true,
                _ = timer.tick() => match &watcher {
                    // Watching: the tick only retries a transient failure.
                    Some(_) if !resolver.reload_retry_pending() => continue,
                    Some(_) => false,
                    // Polling: look again for a way to watch, which also
                    // covers the changes missed meanwhile.
                    None => match start_watcher(&tenants_dir, false) {
                        Some(watch) => {
                            info!(dir = %tenants_dir.display(), "WADDLE_TENANTS_DIR watcher started; no longer polling");
                            watcher = Some(watch);
                            timer = tokio::time::interval_at(
                                tokio::time::Instant::now() + config.retry_interval,
                                config.retry_interval,
                            );
                            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            true
                        }
                        None => false,
                    },
                },
            };
            if let Err(err) = reloader
                .reconcile(
                    full,
                    &resolver,
                    tenant_storage.as_deref(),
                    permission_backend.as_ref(),
                )
                .await
            {
                warn!(%err, dir = %tenants_dir.display(), "WADDLE_TENANTS_DIR hot-reload failed; retaining previous routing table");
            }
        }
    })
}

fn start_watcher(dir: &Path, announce: bool) -> Option<TenantsDirWatcher> {
    match TenantsDirWatcher::start(dir) {
        Ok(watcher) => Some(watcher),
        Err(err) => {
            if announce {
                warn!(%err, dir = %dir.display(), interval = ?TENANTS_DIR_RELOAD_INTERVAL, "cannot watch WADDLE_TENANTS_DIR; polling it instead");
            }
            None
        }
    }
}

/// The next filesystem signal, or pending for ever while no watcher runs.
/// `None` means the watcher is gone.
async fn next_watch_signal(watcher: &mut Option<TenantsDirWatcher>) -> Option<()> {
    match watcher {
        Some(watch) => watch.signals.recv().await,
        None => std::future::pending().await,
    }
}

/// A filesystem watcher on the tenants directory. Any change inside it (a
/// file written, replaced or removed, or a Kubernetes volume swapping its
/// `..data` symlink) is a signal to look again; it carries no detail, because
/// the scan finds out what changed.
struct TenantsDirWatcher {
    _watcher: notify::RecommendedWatcher,
    signals: tokio::sync::mpsc::UnboundedReceiver<()>,
}

impl TenantsDirWatcher {
    fn start(dir: &Path) -> notify::Result<Self> {
        use notify::Watcher as _;
        let (tx, signals) = tokio::sync::mpsc::unbounded_channel();
        let mut watcher = notify::recommended_watcher(
            move |event: notify::Result<notify::Event>| {
                match event {
                    // Reading the manifests is not a change to them.
                    Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => {}
                    Ok(_) => {
                        let _ = tx.send(());
                    }
                    Err(err) => {
                        warn!(%err, "WADDLE_TENANTS_DIR watcher error; reading the directory again");
                        let _ = tx.send(());
                    }
                }
            },
        )?;
        watcher.watch(dir, notify::RecursiveMode::NonRecursive)?;
        Ok(Self {
            _watcher: watcher,
            signals,
        })
    }

    /// Wait until the events stop for `quiet`, or `max` has passed, then
    /// discard those that queued meanwhile: one pass covers them all.
    async fn settle(&mut self, quiet: Duration, max: Duration) {
        let give_up = tokio::time::Instant::now() + max;
        loop {
            let wait = quiet.min(give_up.saturating_duration_since(tokio::time::Instant::now()));
            if wait.is_zero() {
                break;
            }
            match tokio::time::timeout(wait, self.signals.recv()).await {
                Ok(Some(())) => {}
                Ok(None) | Err(_) => break,
            }
        }
        while self.signals.try_recv().is_ok() {}
    }
}

/// The active tenants of the live routing table, rebuilt when the table is
/// replaced.
struct LiveServedTenants {
    resolver: Arc<TenantHostResolver>,
    cache: RwLock<Option<CachedServedTenants>>,
}

struct CachedServedTenants {
    /// The table `tenants` was built from; `None` for a single-tenant
    /// resolver, whose one tenant never changes.
    table: Option<Arc<TenantRoutingTable>>,
    tenants: Arc<[crate::destination::ServedDomains]>,
}

impl LiveServedTenants {
    fn build(&self) -> Arc<[crate::destination::ServedDomains]> {
        self.resolver
            .active_tenants()
            .iter()
            // A tenant whose domains are not canonical serves none through
            // S2S; startup refuses such a configuration.
            .filter_map(|tenant| {
                tenant
                    .service_domains()
                    .served_domains(tenant.xmpp_domain.as_str())
            })
            .collect()
    }
}

impl crate::s2s::route::ServedSource for LiveServedTenants {
    fn tenants(&self) -> Arc<[crate::destination::ServedDomains]> {
        let table = if self.resolver.is_multi_tenant() {
            self.resolver.snapshot().ok()
        } else {
            None
        };
        let current = |cached: &CachedServedTenants| match (&cached.table, &table) {
            (Some(built), Some(table)) => Arc::ptr_eq(built, table),
            (None, None) => true,
            _ => false,
        };
        if let Ok(guard) = self.cache.read() {
            if let Some(cached) = guard.as_ref().filter(|cached| current(cached)) {
                return Arc::clone(&cached.tenants);
            }
        }
        let tenants = self.build();
        if let Ok(mut guard) = self.cache.write() {
            *guard = Some(CachedServedTenants {
                table,
                tenants: Arc::clone(&tenants),
            });
        }
        tenants
    }
}

/// The active tenants of `resolver`, read at every use: a tenant its routing
/// table gains or loses is served, or no longer served, from the next stanza.
pub fn served_tenants_of_resolver(
    resolver: Arc<TenantHostResolver>,
) -> crate::s2s::route::ServedTenants {
    crate::s2s::route::ServedTenants::from_source(Arc::new(LiveServedTenants {
        resolver,
        cache: RwLock::new(None),
    }))
}

#[cfg(test)]
mod display_name_tests {
    use super::server_display_name;

    #[test]
    fn display_name_is_trimmed_and_bounded() {
        assert_eq!(server_display_name(None), None);
        assert_eq!(server_display_name(Some("  ")), None);
        assert_eq!(server_display_name(Some("bad\nname")), None);
        assert_eq!(
            server_display_name(Some(" Rawkode Chat ")).as_deref(),
            Some("Rawkode Chat")
        );
        assert_eq!(
            server_display_name(Some(&"x".repeat(80))).map(|n| n.len()),
            Some(64)
        );
    }
}
