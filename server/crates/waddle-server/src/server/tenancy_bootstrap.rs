//! Multi-tenant manifest and OpenFGA startup bootstrap (`WADDLE_TENANTS_DIR`,
//! `WADDLE_DEFAULT_TENANT_ID`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use waddle_broker_core::identity::TenantId;
use waddle_broker_core::permission::TenantAuthzStoreRef;
use waddle_extensions::PluginId;
use waddle_xmpp::telemetry::attributes::{TenantManifestRejection, TenantPurgeOutcome};
use waddle_xmpp::telemetry::reliability::{add_tenant_manifest_rejected, add_tenant_purge_request};

use crate::server::tenant_purge::{TenantPurgeRequest, PURGE_REQUEST_EXTENSION};

/// Per-tenant manifest JSON written into `WADDLE_TENANTS_DIR` (`<tenant_id>.json`)
/// by the `WaddleTenant` Kubernetes operator.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantManifestSpec {
    #[serde(alias = "tenant_id")]
    pub tenant_id: String,
    #[serde(default, alias = "openfga_store_id")]
    pub openfga_store_id: Option<String>,
    #[serde(default, alias = "openfga_model_id")]
    pub openfga_model_id: Option<String>,
    /// The tenant's administrators: canonical bare JIDs (`local@domain`, no
    /// resource) of accounts of the tenant's own domain. Required: a manifest
    /// without `admins` is rejected (the operator always projects at least
    /// one); an empty list names no administrator.
    pub admins: Vec<String>,
    #[serde(default, alias = "placement_mode")]
    pub placement_mode: Option<String>,
    #[serde(default)]
    pub hostnames: Vec<String>,
    /// Sign-in providers for this tenant. In multi-tenant mode a tenant
    /// without providers has sign-in disabled; it never inherits the
    /// server-wide `WADDLE_AUTH_PROVIDERS_JSON` set.
    #[serde(default)]
    pub auth_providers: Vec<crate::auth::TenantAuthProviderSpec>,
    /// Extra browser origins trusted for this tenant only: allowed by CORS
    /// and as sign-in return URLs (e.g. a web client served from another
    /// host than the tenant's server hostnames).
    #[serde(default, alias = "cors_origins")]
    pub cors_origins: Vec<String>,
    /// Origin of the web app whose `/api/giphy` proxy serves this tenant's
    /// GIF search; clients fall back to the tenant's server when unset.
    #[serde(default, alias = "gif_proxy_origin")]
    pub gif_proxy_origin: Option<String>,
    /// The name this tenant's server goes by, advertised as its XEP-0030
    /// disco#info identity name; clients show the domain alone when unset.
    #[serde(default, alias = "display_name")]
    pub display_name: Option<String>,
    /// Federation between this tenant and other tenants of the same server.
    #[serde(default)]
    pub federation: TenantFederationSpec,
    /// The rooms this tenant's configuration declares
    /// ([`crate::server::declared_rooms`]). When omitted the tenant has the
    /// built-in rooms; an empty list declares none.
    #[serde(default)]
    pub rooms: Option<Vec<crate::server::declared_rooms::TenantRoomSpec>>,
    /// The extension and brokered-inference policy of this tenant. A tenant
    /// whose manifest omits it approves no provider and no model, so none of
    /// its invocations may use brokered inference.
    #[serde(default)]
    pub extensions: Option<TenantExtensionsPolicySpec>,
    /// Resource limits the operator sets for this tenant.
    #[serde(default)]
    pub quotas: Option<TenantQuotasSpec>,
    /// The APNs and FCM credentials this tenant's branded apps are notified
    /// through. A tenant without them has no APNs or FCM delivery; only the
    /// default tenant falls back to the deployment's `WADDLE_APNS_*` and
    /// `WADDLE_FCM_*` environment.
    #[serde(default)]
    pub push: Option<TenantPushSpec>,
    /// Whether this tenant may use audio/video calls and how much of the
    /// SFU it may hold. A tenant whose manifest omits it has calls enabled
    /// with no limit of its own ([`crate::server::tenant_calls`]).
    #[serde(default)]
    pub calls: Option<TenantCallsSpec>,
}

/// The `calls` block of a tenant manifest (`WaddleTenant.spec.calls`).
/// The limits are the tenant's calls quota, counted in its own database; one
/// it leaves out takes the deployment's default
/// (`docs/operations/tenant-calls.md`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TenantCallsSpec {
    /// Calls on for this tenant. `false` refuses every call join.
    #[serde(default = "calls_enabled_by_default")]
    pub enabled: bool,
    /// Most calls of this tenant in progress at once (at least 1).
    #[serde(default)]
    pub max_concurrent_rooms: Option<u32>,
    /// Most participants in one room (at least 2: a call needs two).
    #[serde(default)]
    pub max_participants_per_room: Option<u32>,
    /// Join-token lifetime in seconds, from 30 to the SFU's hard cap of
    /// 3600. The SFU's own `LIVEKIT_TOKEN_TTL_SECONDS` still bounds it.
    #[serde(default)]
    pub token_ttl_seconds: Option<u32>,
    /// Days this tenant's audit trail is kept (at least 1, never below the
    /// deployment's minimum). Without it the deployment's default applies.
    #[serde(default)]
    pub audit_retention_days: Option<u32>,
    /// Calls of this tenant may be recorded. This and the settings below
    /// take the deployment's value when left out
    /// ([`crate::server::tenant_call_settings`]).
    #[serde(default)]
    pub recording_enabled: Option<bool>,
    /// Days a recording is kept (at least 1, never above the deployment's
    /// maximum).
    #[serde(default)]
    pub recording_retention_days: Option<u32>,
    /// Calls of this tenant may be captioned.
    #[serde(default)]
    pub captions_enabled: Option<bool>,
    /// The language tag of readable notice text and of captions when a call
    /// starts (`en`, `nb-NO`).
    #[serde(default)]
    pub default_language: Option<String>,
    /// Guests may join this tenant's calls.
    #[serde(default)]
    pub guests_enabled: Option<bool>,
    /// Accounts of other tenants may be invited into this tenant's meeting
    /// rooms and may join its calls.
    #[serde(default)]
    pub visitors_enabled: Option<bool>,
    /// Longest lifetime of an ad hoc guest invitation, in seconds (at least
    /// 60, never above the deployment's).
    #[serde(default)]
    pub max_guest_invitation_lifetime_seconds: Option<u32>,
    /// Most recordings of this tenant running at once. 0 allows none. Read
    /// as written, so that a value below 0 is refused as a calls setting
    /// and does not make the whole manifest unparseable.
    #[serde(default)]
    pub max_concurrent_recordings: Option<i64>,
    /// Most captioned calls of this tenant at once. 0 allows none.
    #[serde(default)]
    pub max_concurrent_captioned_calls: Option<i64>,
    /// A LiveKit SFU of this tenant's own. Without it the tenant's calls
    /// run on the deployment's shared SFU (`LIVEKIT_*`).
    #[serde(default)]
    pub sfu: Option<TenantSfuSpec>,
}

/// The `calls.sfu` block of a tenant manifest: a dedicated SFU. Secrets are
/// never in the manifest; each `*File` names a file under this tenant's
/// directory of `WADDLE_TENANT_SECRETS_DIR` (`docs/operations/tenant-calls.md`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TenantSfuSpec {
    /// Client-facing LiveKit URL (`wss://...`).
    pub ws_url: String,
    /// The LiveKit API key: the public id, the `iss` of join tokens.
    pub api_key: String,
    /// File holding the API secret (at least 32 bytes).
    pub api_secret_file: String,
    /// File holding the secret LiveKit signs webhooks with. Defaults to the
    /// API secret, as LiveKit signs webhooks with the key pair.
    #[serde(default)]
    pub webhook_secret_file: Option<String>,
    /// Key name for webhook JWTs when independent of the room API key.
    #[serde(default)]
    pub webhook_api_key: Option<String>,
    /// The SFU's TURN host.
    pub turn_host: String,
    /// TURN over TLS port (default 443).
    #[serde(default)]
    pub turn_tls_port: Option<u16>,
    /// TURN over UDP port (default 3478).
    #[serde(default)]
    pub turn_udp_port: Option<u16>,
    /// File holding the TURN shared secret.
    pub turn_shared_secret_file: String,
    /// Join-token lifetime in seconds (default 600).
    #[serde(default)]
    pub token_ttl_seconds: Option<u32>,
    /// TURN credential lifetime in seconds (default 3600).
    #[serde(default)]
    pub turn_ttl_seconds: Option<u32>,
}

fn calls_enabled_by_default() -> bool {
    true
}

/// The `push` block of a tenant manifest (`WaddleTenant.spec.push`): one
/// tenant's own provider credentials. Each secret file must lie under this
/// tenant's directory of `WADDLE_TENANT_SECRETS_DIR`. A value that is
/// missing or malformed leaves the tenant without that provider, never the
/// deployment's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantPushSpec {
    #[serde(default)]
    pub apns: Option<TenantApnsSpec>,
    #[serde(default)]
    pub fcm: Option<TenantFcmSpec>,
}

/// A tenant's APNs token-based credentials (the tenant's `WADDLE_APNS_*`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantApnsSpec {
    /// The `.p8` token-signing key file.
    #[serde(default)]
    pub key_file: String,
    /// Apple Developer team id (`iss` claim).
    #[serde(default)]
    pub team_id: String,
    /// Id of the key in `keyFile` (`kid` header).
    #[serde(default)]
    pub key_id: String,
    /// The tenant app's bundle id (`apns-topic`).
    #[serde(default)]
    pub bundle_id: String,
}

/// A tenant's FCM credentials (the tenant's `WADDLE_FCM_*`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantFcmSpec {
    /// The service-account JSON key file.
    #[serde(default)]
    pub service_account_file: String,
    /// The tenant's Firebase / Google Cloud project id.
    #[serde(default)]
    pub project_id: String,
    /// The tenant app's Android application id.
    #[serde(default)]
    pub app_id: String,
}

/// The `extensions` block of a tenant manifest (`WaddleTenant.spec.extensions`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantExtensionsPolicySpec {
    /// Extensions enabled for this tenant, as the manifest spells them. An
    /// entry that is not a valid plugin id disables this tenant's extensions
    /// ([`Self::enabled_plugin_ids`]) and never rejects the manifest.
    #[serde(default)]
    pub enabled_plugins: Vec<String>,
    /// Inference providers this tenant approves (`openrouter`).
    #[serde(default)]
    pub approved_providers: Vec<String>,
    /// Model identifiers this tenant approves.
    #[serde(default)]
    pub approved_models: Vec<String>,
    /// Whether inference for this tenant must use a Zero Data Retention route.
    #[serde(default)]
    pub zdr_required: bool,
    /// Per-plugin settings of this tenant's own plugin instances, keyed by
    /// plugin id. A tenant's module configuration, secret files and provider
    /// webhook secrets come from here and nowhere else: the deployment
    /// catalog's values are never given to a tenant that has a manifest.
    /// A key that is not a valid plugin id disables this tenant's extensions
    /// ([`Self::module_settings`]).
    #[serde(default)]
    pub modules: std::collections::BTreeMap<String, TenantExtensionModuleSpec>,
}

/// One plugin's settings in `extensions.modules.<plugin>` of a tenant manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantExtensionModuleSpec {
    /// Guest configuration of this tenant's instance of the plugin.
    #[serde(default)]
    pub config: serde_json::Value,
    /// Config key -> secret file, injected into `config` as a string. Each
    /// path must be absolute and lie under this tenant's directory of
    /// `WADDLE_TENANT_SECRETS_DIR`.
    #[serde(default)]
    pub config_secret_files: std::collections::BTreeMap<String, String>,
    /// Bare room JIDs this tenant's instance may post into from provider
    /// webhook deliveries. Every room must be on this tenant's own MUC
    /// domain; a room of another domain keeps the tenant from getting an
    /// extension runtime. The catalog's grants never reach a tenant with a
    /// manifest.
    #[serde(default)]
    pub provider_room_grants: Vec<String>,
    /// Provider webhooks delivered to this tenant's instance, keyed by
    /// provider id. The secret is this tenant's: another tenant running the
    /// same plugin never accepts a delivery signed with it.
    #[serde(default)]
    pub provider_webhooks: std::collections::BTreeMap<String, TenantProviderWebhookSpec>,
}

/// One provider's webhook ingress of a tenant's plugin instance.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantProviderWebhookSpec {
    /// File holding the HMAC-SHA256 secret, under this tenant's directory of
    /// `WADDLE_TENANT_SECRETS_DIR`.
    pub secret_file: String,
    /// Header naming the provider event type (default `x-provider-event`).
    #[serde(default)]
    pub event_header: Option<String>,
    /// Header carrying the delivery id (default `x-provider-delivery`).
    #[serde(default)]
    pub delivery_header: Option<String>,
    /// Header carrying the signature (default `x-provider-signature-256`).
    #[serde(default)]
    pub signature_header: Option<String>,
    /// Prefix of the signature value (default `sha256=`).
    #[serde(default)]
    pub signature_prefix: Option<String>,
}

/// An `extensions.enabledPlugins` or `extensions.modules` key that is not a
/// valid plugin id.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("extensions plugin entry {entry:?} is not a valid plugin id")]
pub struct InvalidEnabledPlugin {
    pub entry: String,
}

impl TenantExtensionsPolicySpec {
    /// The plugin ids `enabledPlugins` names, or the first entry that is not
    /// a valid plugin id.
    pub fn enabled_plugin_ids(
        &self,
    ) -> Result<std::collections::BTreeSet<PluginId>, InvalidEnabledPlugin> {
        self.enabled_plugins
            .iter()
            .map(|entry| {
                PluginId::try_new(entry.clone()).map_err(|_| InvalidEnabledPlugin {
                    entry: entry.clone(),
                })
            })
            .collect()
    }

    /// The per-plugin settings of `modules`, keyed by typed plugin id, or the
    /// first key that is not a valid plugin id.
    pub fn module_settings(
        &self,
    ) -> Result<std::collections::BTreeMap<PluginId, TenantExtensionModuleSpec>, InvalidEnabledPlugin>
    {
        self.modules
            .iter()
            .map(|(entry, spec)| {
                PluginId::try_new(entry.clone())
                    .map(|plugin| (plugin, spec.clone()))
                    .map_err(|_| InvalidEnabledPlugin {
                        entry: entry.clone(),
                    })
            })
            .collect()
    }
}

/// The `quotas` block of a tenant manifest (`WaddleTenant.spec.quotas`),
/// limited to the limits the server enforces. A limit the manifest leaves
/// out is not enforced; `0` is a limit that admits nothing.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantQuotasSpec {
    /// Most XMPP sessions the tenant may have bound at once.
    #[serde(default)]
    pub max_concurrent_connections: Option<u32>,
    /// Most rooms the tenant may have, counting channels and ad-hoc rooms
    /// but not group conversations.
    #[serde(default)]
    pub max_rooms: Option<u32>,
    /// Most bytes of uploaded files (XEP-0363) the tenant may hold,
    /// counting slots granted but not yet used.
    #[serde(default)]
    pub max_storage_bytes: Option<u64>,
    /// Brokered inference spend this tenant may use, in microcents.
    #[serde(default)]
    pub max_inference_spend_microcents: Option<u64>,
}

/// Federation of one tenant with the other tenants hosted by the same server
/// process (`docs/operations/co-hosted-tenant-federation.md`).
///
/// Co-hosted tenants federate like remote servers, so a tenant lists no
/// peers. Their accounts reach each other's rooms and Spaces as remote
/// principals, under standard XEP-0045 and XEP-0060 rules: public rooms and
/// Spaces are listed, and the room's or Space's tenant decides every request
/// on its own membership, ban and moderation rules. Neither tenant reads the
/// other's accounts, sessions or stores.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TenantFederationSpec {
    /// Removed. A manifest that still carries `peers` loads, and the value
    /// is ignored; this tolerance goes once no manifest carries the key.
    #[serde(default, rename = "peers")]
    _peers: Vec<serde_json::Value>,
    /// Remote domains this tenant trusts to home its owners, admins and
    /// moderators (ADR-0020 D8): fully qualified, canonical DNS names this
    /// server does not serve. They are this tenant's own list: another
    /// tenant of the same server honours none of them. A manifest that
    /// omits it trusts no remote home; the S2S snapshot's
    /// `admission.trusted_homes` is read only for a tenant that has no
    /// manifest (the default tenant of a server started without
    /// `WADDLE_TENANTS_DIR`).
    #[serde(default)]
    pub trusted_homes: Vec<String>,
}

/// Sorted `*.json` manifest and `*.purge` request file paths in `dir`, or `None` when `dir` does not exist
/// yet (e.g. before any `WaddleTenant` ConfigMap has mounted).
async fn manifest_paths(dir: &Path) -> anyhow::Result<Option<Vec<PathBuf>>> {
    if !tokio::fs::try_exists(dir).await.unwrap_or(false) {
        return Ok(None);
    }
    let mut entries = tokio::fs::read_dir(dir).await.map_err(|err| {
        anyhow::anyhow!("failed to read WADDLE_TENANTS_DIR {}: {err}", dir.display())
    })?;
    let mut paths = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(|err| {
        anyhow::anyhow!(
            "failed to iterate WADDLE_TENANTS_DIR {}: {err}",
            dir.display()
        )
    })? {
        let path = entry.path();
        if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("json" | PURGE_REQUEST_EXTENSION)
        ) {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(Some(paths))
}

/// The bytes of one manifest file. An unreadable file is that one tenant's
/// problem: the caller logs and counts it, and the other tenants still load.
async fn read_manifest(path: &Path) -> Result<Vec<u8>, std::io::Error> {
    tokio::fs::read(path).await
}

/// Fold one file into the digest of the directory: its name and the digest
/// of its content (that of the empty content when it is unreadable).
fn fold_file_digest(hasher: &mut Sha256, path: &Path, content_digest: &[u8; 32]) {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    hasher.update((file_name.len() as u64).to_be_bytes());
    hasher.update(file_name.as_bytes());
    hasher.update(content_digest);
}

/// Why one manifest file is not a usable [`TenantManifestSpec`].
#[derive(Debug, thiserror::Error)]
enum ManifestError {
    #[error("failed to parse tenant manifest {path}: {source}")]
    Malformed {
        path: String,
        source: serde_json::Error,
    },
    #[error("invalid tenant_id '{tenant_id}' in {path}: {source}")]
    InvalidTenantId {
        path: String,
        tenant_id: String,
        source: waddle_broker_core::identity::IdentityError,
    },
}

impl ManifestError {
    fn rejection(&self) -> TenantManifestRejection {
        match self {
            Self::Malformed { .. } => TenantManifestRejection::Malformed,
            Self::InvalidTenantId { .. } => TenantManifestRejection::InvalidTenantId,
        }
    }
}

fn parse_manifest(path: &Path, raw: &[u8]) -> Result<TenantManifestSpec, ManifestError> {
    let spec: TenantManifestSpec =
        serde_json::from_slice(raw).map_err(|source| ManifestError::Malformed {
            path: path.display().to_string(),
            source,
        })?;
    TenantId::parse(&spec.tenant_id).map_err(|source| ManifestError::InvalidTenantId {
        path: path.display().to_string(),
        tenant_id: spec.tenant_id.clone(),
        source,
    })?;
    Ok(spec)
}

/// A manifest file that could not be turned into a [`TenantManifestSpec`].
#[derive(Debug, Clone)]
pub struct RejectedManifestFile {
    pub path: PathBuf,
    /// The tenant the file is for: the `tenantId` it declares when it is
    /// JSON that names one, otherwise its file stem.
    pub tenant_hint: String,
    /// The file could not be read (as opposed to being invalid). The tenant
    /// it belongs to keeps serving its previous manifest while this lasts.
    pub unreadable: bool,
}

/// Every `*.json` manifest of a tenants directory, each handled on its own.
#[derive(Debug)]
pub struct ManifestSet {
    /// Digest over all files, including the rejected ones, so fixing a file
    /// triggers a reload.
    pub digest: [u8; 32],
    pub manifests: Vec<TenantManifestSpec>,
    pub rejected_files: Vec<RejectedManifestFile>,
    /// Valid `<tenantId>.purge` requests of the same snapshot. They are
    /// instructions only for a tenant with no manifest in this set.
    pub purge_requests: Vec<TenantPurgeRequest>,
    /// Digest of the file each valid manifest was read from, by tenant id:
    /// equal digests mean the tenant's manifest did not change.
    pub spec_digests: HashMap<String, [u8; 32]>,
}

impl ManifestSet {
    /// The rejected files that belong to `tenant_id`.
    pub fn rejected_files_of<'a>(
        &'a self,
        tenant_id: &'a TenantId,
    ) -> impl Iterator<Item = &'a RejectedManifestFile> {
        self.rejected_files
            .iter()
            .filter(move |file| file.tenant_hint == tenant_id.as_str())
    }
}

/// The `tenantId` a manifest declares, when it is JSON that names one.
fn declared_tenant_id(raw: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(raw)
        .ok()?
        .get("tenantId")?
        .as_str()
        .map(str::to_owned)
}

fn tenant_hint(path: &Path, raw: &[u8]) -> String {
    declared_tenant_id(raw)
        .or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// What the name and content of one file of the tenants directory make of it.
#[derive(Debug)]
enum ScannedKind {
    /// A manifest, or why it is invalid and the tenant its file is for.
    Manifest(Box<Result<TenantManifestSpec, (ManifestError, String)>>),
    Purge(Result<TenantPurgeRequest, String>),
    Unreadable(String),
}

/// One file of the tenants directory as the last scan left it.
#[derive(Debug)]
struct ScannedFile {
    path: PathBuf,
    /// Digest of the file content; that of the empty content when unreadable.
    digest: [u8; 32],
    kind: ScannedKind,
    /// What the file looked like when it was read, when it may stand in for
    /// reading it again. Absent for a file that cannot be told from a later
    /// rewrite (see [`STAMP_SETTLE`]) and for one that was unreadable.
    stamp: Option<FileStamp>,
}

/// Cheap identity of a file: a change of content changes at least one of its
/// size, modification time or inode (a Kubernetes projected volume swaps in
/// new files, so its inodes change with every update).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    ident: (u64, u64),
}

impl FileStamp {
    fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok()?,
            #[cfg(unix)]
            ident: (metadata.dev(), metadata.ino()),
        })
    }
}

/// A file modified less than this before it was read could be rewritten with
/// the same size and modification time (timestamps have a coarse
/// granularity), so its stamp is not trusted and it is read again next scan.
const STAMP_SETTLE: Duration = Duration::from_secs(2);

/// Remembers the files of a tenants directory between scans so a scan reads
/// only what changed: a file whose [`FileStamp`] is unchanged is not read
/// again. A full scan ignores the memory, as the periodic safety resync does.
#[derive(Debug, Default)]
pub struct ManifestScanner {
    files: HashMap<PathBuf, Arc<ScannedFile>>,
}

/// The files of a tenants directory at one scan.
#[derive(Debug)]
pub struct ManifestScan {
    /// Digest over all files, including the rejected ones, so fixing a file
    /// triggers a reload.
    pub digest: [u8; 32],
    /// How many files this scan had to read (the rest came from memory).
    pub files_read: usize,
    files: Vec<Arc<ScannedFile>>,
}

impl ManifestScanner {
    /// Scan `dir`, reading only the files that changed since the last scan
    /// unless `full` is set. Returns `Ok(None)` when `dir` does not exist yet.
    pub async fn scan(&mut self, dir: &Path, full: bool) -> anyhow::Result<Option<ManifestScan>> {
        let Some(paths) = manifest_paths(dir).await? else {
            self.files.clear();
            return Ok(None);
        };
        let started = SystemTime::now();
        let mut hasher = Sha256::new();
        let mut files_read = 0;
        let mut files = Vec::with_capacity(paths.len());
        let mut remembered = HashMap::with_capacity(paths.len());
        for path in paths {
            let stamp = tokio::fs::metadata(&path)
                .await
                .ok()
                .and_then(|metadata| FileStamp::of(&metadata));
            let known = self
                .files
                .get(&path)
                .filter(|file| !full && file.stamp.is_some() && file.stamp == stamp);
            let file = match known {
                Some(file) => Arc::clone(file),
                None => {
                    files_read += 1;
                    let settled = stamp.filter(|stamp| {
                        stamp
                            .modified
                            .checked_add(STAMP_SETTLE)
                            .is_some_and(|settled| settled <= started)
                    });
                    Arc::new(scan_file(path.clone(), settled).await)
                }
            };
            fold_file_digest(&mut hasher, &path, &file.digest);
            remembered.insert(path, Arc::clone(&file));
            files.push(file);
        }
        self.files = remembered;
        Ok(Some(ManifestScan {
            digest: hasher.finalize().into(),
            files_read,
            files,
        }))
    }
}

async fn scan_file(path: PathBuf, stamp: Option<FileStamp>) -> ScannedFile {
    let raw = read_manifest(&path).await;
    let digest = Sha256::digest(raw.as_deref().unwrap_or_default()).into();
    let read_failed = raw.is_err();
    let is_purge = path.extension().and_then(|ext| ext.to_str()) == Some(PURGE_REQUEST_EXTENSION);
    let kind = match raw {
        Err(err) if is_purge => ScannedKind::Purge(Err(err.to_string())),
        Err(err) => ScannedKind::Unreadable(err.to_string()),
        Ok(raw) if is_purge => {
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default();
            ScannedKind::Purge(TenantPurgeRequest::parse(stem, &raw).map_err(|e| e.to_string()))
        }
        Ok(raw) => ScannedKind::Manifest(Box::new(
            parse_manifest(&path, &raw).map_err(|err| (err, tenant_hint(&path, &raw))),
        )),
    };
    ScannedFile {
        path,
        digest,
        stamp: stamp.filter(|_| !read_failed),
        kind,
    }
}

impl ManifestScan {
    /// Interpret the files as a [`ManifestSet`]. Each manifest stands alone:
    /// an unreadable or invalid file is logged, counted
    /// (`xmpp.tenancy.manifest.rejected`) and reported in
    /// [`ManifestSet::rejected_files`], so one bad manifest never takes the
    /// other tenants down. This logs and counts for every file on every
    /// call, whether or not the scan read it again.
    pub fn into_set(self) -> ManifestSet {
        let mut manifests = Vec::with_capacity(self.files.len());
        let mut rejected_files = Vec::new();
        let mut purge_requests = Vec::new();
        let mut spec_digests: HashMap<String, [u8; 32]> = HashMap::new();
        for file in &self.files {
            let path = &file.path;
            match &file.kind {
                ScannedKind::Purge(Ok(request)) => purge_requests.push(request.clone()),
                ScannedKind::Purge(Err(err)) => {
                    warn!(path = %path.display(), %err, "tenant purge request is refused; no data is deleted");
                    add_tenant_purge_request(TenantPurgeOutcome::Rejected);
                }
                ScannedKind::Unreadable(err) => {
                    warn!(path = %path.display(), %err, "tenant manifest is unreadable; its tenant is disabled unless it is already serving");
                    add_tenant_manifest_rejected(TenantManifestRejection::Unreadable);
                    rejected_files.push(RejectedManifestFile {
                        path: path.clone(),
                        tenant_hint: tenant_hint(path, &[]),
                        unreadable: true,
                    });
                }
                ScannedKind::Manifest(parsed) => match parsed.as_ref() {
                    Ok(spec) => {
                        spec_digests
                            .entry(spec.tenant_id.clone())
                            .and_modify(|existing| {
                                // A tenant named by several files changes when any does.
                                let mut hasher = Sha256::new();
                                hasher.update(*existing);
                                hasher.update(file.digest);
                                *existing = hasher.finalize().into();
                            })
                            .or_insert(file.digest);
                        manifests.push(spec.clone());
                    }
                    Err((err, tenant_hint)) => {
                        warn!(path = %path.display(), %err, "tenant manifest is invalid; its tenant is disabled");
                        add_tenant_manifest_rejected(err.rejection());
                        rejected_files.push(RejectedManifestFile {
                            path: path.clone(),
                            tenant_hint: tenant_hint.clone(),
                            unreadable: false,
                        });
                    }
                },
            }
        }
        ManifestSet {
            digest: self.digest,
            manifests,
            rejected_files,
            purge_requests,
            spec_digests,
        }
    }
}

/// Loads every `*.json` manifest of `dir`, reading each file (see
/// [`ManifestScanner`] for the incremental form).
///
/// Returns `Ok(None)` when `dir` does not exist yet.
pub async fn load_tenant_manifest_set(dir: &Path) -> anyhow::Result<Option<ManifestSet>> {
    Ok(ManifestScanner::default()
        .scan(dir, true)
        .await?
        .map(ManifestScan::into_set))
}

/// [`load_tenant_manifest_set`] as a digest and the parsed manifests.
pub async fn load_tenant_manifests_with_digest(
    dir: &Path,
) -> anyhow::Result<Option<([u8; 32], Vec<TenantManifestSpec>)>> {
    Ok(load_tenant_manifest_set(dir)
        .await?
        .map(|set| (set.digest, set.manifests)))
}

/// Loads all `*.json` tenant manifest specs from `dir`, leaving out (and
/// counting) each manifest that cannot be read or parsed.
///
/// If `dir` does not exist yet, returns an empty list rather than failing
/// startup.
pub async fn load_tenant_manifests(dir: &Path) -> anyhow::Result<Vec<TenantManifestSpec>> {
    match load_tenant_manifests_with_digest(dir).await? {
        Some((_, specs)) => Ok(specs),
        None => {
            info!(path = %dir.display(), "WADDLE_TENANTS_DIR does not exist yet; skipping manifest scan");
            Ok(Vec::new())
        }
    }
}

/// Extracts pre-provisioned OpenFGA `(tenant_id, store_id, model_id)` entries
/// from loaded tenant manifests.
pub fn extract_openfga_store_refs(
    manifests: &[TenantManifestSpec],
) -> anyhow::Result<Vec<TenantAuthzStoreRef>> {
    let mut refs = Vec::new();
    for spec in manifests {
        let (Some(store_id), Some(model_id)) = (
            spec.openfga_store_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty()),
            spec.openfga_model_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty()),
        ) else {
            continue;
        };
        let tenant_id = TenantId::parse(&spec.tenant_id).map_err(|err| {
            anyhow::anyhow!("invalid tenant_id '{}' in manifest: {err}", spec.tenant_id)
        })?;
        refs.push(TenantAuthzStoreRef {
            tenant_id,
            store_id: store_id.to_owned(),
            model_version: model_id.to_owned(),
        });
    }
    Ok(refs)
}
