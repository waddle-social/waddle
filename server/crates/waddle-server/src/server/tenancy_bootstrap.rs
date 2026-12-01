//! Multi-tenant Turso + OpenFGA startup bootstrap (`WADDLE_TENANTS_DIR`,
//! `WADDLE_TURSO_*`, `WADDLE_DEFAULT_TENANT_ID`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use waddle_broker_core::identity::TenantId;
use waddle_broker_core::permission::{PermissionBackend, TenantAuthzStoreRef};
use waddle_broker_core::quotas::TenantResourceQuotas;
use waddle_extensions::PluginId;
use waddle_tenancy::turso_store::TursoPoolConfig;
use waddle_xmpp::telemetry::attributes::TenantManifestRejection;
use waddle_xmpp::telemetry::reliability::add_tenant_manifest_rejected;

use crate::config::TursoRuntimeConfig;
use crate::db::tenant_registry::ServerTenantRegistry;
use crate::db::turso_tenant_store::ServerTursoTenantStore;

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
    #[serde(default)]
    pub owners: Vec<String>,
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
}

/// The `extensions` block of a tenant manifest (`WaddleTenant.spec.extensions`).
#[derive(Debug, Clone, Default, Deserialize)]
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
}

/// An `extensions.enabledPlugins` entry that is not a valid plugin id.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("extensions.enabledPlugins entry {entry:?} is not a valid plugin id")]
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
}

/// The `quotas` block of a tenant manifest (`WaddleTenant.spec.quotas`),
/// limited to the limits the server enforces.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantQuotasSpec {
    /// Brokered inference spend this tenant may use, in microcents.
    #[serde(default)]
    pub max_inference_spend_microcents: Option<u64>,
}

/// Federation of one tenant with the other tenants hosted by the same server
/// process (`docs/operations/co-hosted-tenant-federation.md`).
///
/// Two tenants federate only when each lists the other in `peers`. Their
/// accounts then reach each other's rooms whose `federated` setting is on,
/// as remote occupants: the room's tenant decides every request on its own
/// membership, ban and moderation rules, and neither tenant reads the
/// other's accounts, sessions or stores.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TenantFederationSpec {
    /// Tenant ids (XMPP account domains) of the same server this tenant
    /// federates with.
    #[serde(default)]
    pub peers: Vec<String>,
}

/// Sorted `*.json` file paths in `dir`, or `None` when `dir` does not exist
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
        if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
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

fn hash_manifest(hasher: &mut Sha256, path: &Path, raw: &[u8]) {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    hasher.update((file_name.len() as u64).to_be_bytes());
    hasher.update(file_name.as_bytes());
    hasher.update((raw.len() as u64).to_be_bytes());
    hasher.update(raw);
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

/// Loads every `*.json` manifest of `dir`. Each manifest stands alone: an
/// unreadable or invalid file is logged, counted
/// (`xmpp.tenancy.manifest.rejected`) and reported in
/// [`ManifestSet::rejected_files`], so one bad manifest never takes the
/// other tenants down.
///
/// Returns `Ok(None)` when `dir` does not exist yet.
pub async fn load_tenant_manifest_set(dir: &Path) -> anyhow::Result<Option<ManifestSet>> {
    let Some(paths) = manifest_paths(dir).await? else {
        return Ok(None);
    };
    let mut hasher = Sha256::new();
    let mut manifests = Vec::with_capacity(paths.len());
    let mut rejected_files = Vec::new();
    for path in paths {
        let raw = read_manifest(&path).await;
        hash_manifest(&mut hasher, &path, raw.as_deref().unwrap_or_default());
        match raw {
            Err(err) => {
                warn!(path = %path.display(), %err, "tenant manifest is unreadable; its tenant is disabled unless it is already serving");
                add_tenant_manifest_rejected(TenantManifestRejection::Unreadable);
                let tenant_hint = tenant_hint(&path, &[]);
                rejected_files.push(RejectedManifestFile {
                    path,
                    tenant_hint,
                    unreadable: true,
                });
            }
            Ok(raw) => match parse_manifest(&path, &raw) {
                Ok(spec) => manifests.push(spec),
                Err(err) => {
                    warn!(path = %path.display(), %err, "tenant manifest is invalid; its tenant is disabled");
                    add_tenant_manifest_rejected(err.rejection());
                    let tenant_hint = tenant_hint(&path, &raw);
                    rejected_files.push(RejectedManifestFile {
                        path,
                        tenant_hint,
                        unreadable: false,
                    });
                }
            },
        }
    }
    Ok(Some(ManifestSet {
        digest: hasher.finalize().into(),
        manifests,
        rejected_files,
    }))
}

/// [`load_tenant_manifest_set`] as a digest and the parsed manifests.
pub async fn load_tenant_manifests_with_digest(
    dir: &Path,
) -> anyhow::Result<Option<([u8; 32], Vec<TenantManifestSpec>)>> {
    Ok(load_tenant_manifest_set(dir)
        .await?
        .map(|set| (set.digest, set.manifests)))
}

/// Computes the same digest as [`load_tenant_manifests_with_digest`] without
/// parsing JSON, for cheap polling change detection.
pub async fn hash_tenants_dir(dir: &Path) -> anyhow::Result<Option<[u8; 32]>> {
    let Some(paths) = manifest_paths(dir).await? else {
        return Ok(None);
    };
    let mut hasher = Sha256::new();
    for path in paths {
        let raw = read_manifest(&path).await;
        hash_manifest(&mut hasher, &path, raw.as_deref().unwrap_or_default());
    }
    Ok(Some(hasher.finalize().into()))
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

/// The stores [`bootstrap_turso_tenant_registry`] opened, and the manifest
/// tenants whose own store could not be provisioned.
pub struct TursoTenantBootstrap {
    pub registry: Arc<ServerTenantRegistry>,
    /// Manifest tenants that failed provisioning. They stay out of the
    /// routing table; every other tenant is unaffected.
    pub unprovisioned: Vec<TenantId>,
}

/// Initializes [`ServerTursoTenantStore`] and [`ServerTenantRegistry`] under
/// `turso_cfg.data_dir` and provisions `default_tenant` plus every tenant
/// declared in `manifests`.
///
/// The default tenant must provision. A manifest tenant that cannot is
/// logged, counted (`xmpp.tenancy.manifest.rejected`) and reported in
/// [`TursoTenantBootstrap::unprovisioned`]; it disables only itself.
pub async fn bootstrap_turso_tenant_registry(
    turso_cfg: &TursoRuntimeConfig,
    default_tenant: &TenantId,
    manifests: &[TenantManifestSpec],
    permission_backend: Option<Arc<dyn PermissionBackend>>,
) -> anyhow::Result<TursoTenantBootstrap> {
    tokio::fs::create_dir_all(&turso_cfg.data_dir)
        .await
        .map_err(|err| {
            anyhow::anyhow!(
                "failed to create Turso tenant data directory {}: {err}",
                turso_cfg.data_dir.display()
            )
        })?;
    let pool_config = TursoPoolConfig {
        rlimit_nofile_override: turso_cfg.rlimit_nofile,
        reserved_fds: turso_cfg.reserved_fds,
    };
    let turso_store = ServerTursoTenantStore::new(&turso_cfg.data_dir, pool_config, None)
        .map_err(|err| anyhow::anyhow!("failed to initialize ServerTursoTenantStore: {err}"))?;
    let registry = ServerTenantRegistry::new(
        turso_store.into_store_arc(),
        permission_backend,
        TenantResourceQuotas::default(),
    )
    .map_err(|err| anyhow::anyhow!("failed to initialize ServerTenantRegistry: {err}"))?;

    let mut tenants_to_provision = vec![default_tenant.clone()];
    let mut seen = HashSet::from([default_tenant.clone()]);
    for spec in manifests {
        match TenantId::parse(&spec.tenant_id) {
            Ok(tid) => {
                if seen.insert(tid.clone()) {
                    tenants_to_provision.push(tid);
                }
            }
            Err(err) => {
                warn!(tenant_id = %spec.tenant_id, %err, "skipping invalid tenant manifest");
            }
        }
    }

    let mut unprovisioned = Vec::new();
    for tenant_id in &tenants_to_provision {
        match registry.ensure_tenant(tenant_id).await {
            Ok(_) => info!(tenant_id = %tenant_id, "Ensured Turso tenant store"),
            Err(err) if tenant_id == default_tenant => {
                return Err(anyhow::anyhow!(
                    "failed to provision Turso tenant '{tenant_id}': {err}"
                ));
            }
            Err(err) => {
                warn!(tenant_id = %tenant_id, %err, "failed to provision tenant store; its tenant is disabled");
                add_tenant_manifest_rejected(TenantManifestRejection::ProvisioningFailed);
                unprovisioned.push(tenant_id.clone());
            }
        }
    }

    Ok(TursoTenantBootstrap {
        registry: Arc::new(registry),
        unprovisioned,
    })
}
