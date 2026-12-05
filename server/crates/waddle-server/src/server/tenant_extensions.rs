//! Each tenant's own extension runtime.
//!
//! The deployment's extension catalog (`WADDLE_EXTENSIONS_JSON`) lists the
//! extensions this process can run. A tenant runs the catalog entries its
//! manifest enables (`extensions.enabledPlugins`), each in an
//! [`ExtensionManager`] of its own: bound to the tenant, with actors of its
//! own and a launch-signing key derived for it. Only compiled components
//! are shared between tenants, through one [`ExtensionLoader`]; every
//! invocation instantiates its component in a fresh store.
//!
//! - The deployment's default tenant without a manifest runs the whole
//!   catalog.
//! - A tenant whose manifest has no `extensions` block runs none.
//! - A manifest whose `enabledPlugins` or `modules` names an invalid plugin
//!   id disables that tenant's extensions, with a warning and
//!   `xmpp.tenancy.extensions.disabled`; the manifest itself stays accepted.
//!
//! A tenant's plugin instance is configured from its own manifest only
//! (`extensions.modules.<plugin>`): its `config`, its `configSecretFiles`,
//! the secrets of its provider webhooks and the rooms (`providerRoomGrants`,
//! each on the tenant's own MUC domain) its webhooks may post into. The
//! catalog supplies the artifact and capability grants, never a tenant's
//! configuration, secrets or rooms. Secret files must lie under `<WADDLE_TENANT_SECRETS_DIR>/<tenant
//! id>/`, so one tenant's manifest cannot name another's. Only the default
//! tenant without a manifest runs the catalog's own configuration and the
//! deployment's `WADDLE_PROVIDER_*` webhook secrets.
//!
//! Every caller resolves the runtime from the tenant of its authenticated
//! context (the session, the room's service, the HTTP `Host`), never from a
//! payload. A tenant without a runtime has no extensions: lookups answer
//! `None` and callers deny.
//!
//! A reload swaps the tenants' policies first, so a runtime whose plugin set
//! no longer matches its tenant's policy stops serving at once, then builds
//! the runtimes that changed and swaps them in under a new generation. The
//! runtime of a tenant that is removed or rebuilt has its `live` token
//! cancelled.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use jid::{BareJid, DomainPart};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use waddle_broker_core::identity::TenantId;
use waddle_broker_core::quotas::{TenantResourceController, TenantResourceQuotas};
use waddle_extensions::host_tools::ExtensionHostTools;
use waddle_extensions::runtime::ExtensionInferenceHost;
use waddle_extensions::{
    ExtensionConfig, ExtensionLoader, ExtensionManager, ExtensionModuleConfig, PluginId,
};
use waddle_xmpp::commands::CommandRegistry;
use waddle_xmpp::telemetry::attributes::TenantExtensionsFault;
use waddle_xmpp::telemetry::reliability::add_tenant_extensions_disabled;

use crate::server::routes::extension_webhooks::{ProviderIngressHeaders, ProviderIngressRegistry};
use crate::server::tenancy_bootstrap::{TenantExtensionModuleSpec, TenantManifestSpec};
use crate::server::tenant_routing::{ResolvedTenant, TenantHostResolver};

/// HKDF salt of per-tenant launch-signing keys.
const LAUNCH_SIGNING_SALT: &[u8] = b"waddle.extensions.launch-signing.v1";

/// One tenant's extension runtime.
pub struct TenantExtensionRuntime {
    tenant_id: TenantId,
    account_domain: DomainPart,
    muc_domain: DomainPart,
    extensions_service: BareJid,
    generation: u64,
    policy: Arc<TenantExtensionsPolicy>,
    /// The module configurations this runtime's manager was built from.
    modules: Vec<ExtensionModuleConfig>,
    ingress: RuntimeIngress,
    manager: Arc<ExtensionManager>,
    /// The tenant's XEP-0050 extension commands, scoped to the tenant.
    commands: Arc<CommandRegistry>,
    live: CancellationToken,
}

/// Which provider webhook secrets verify deliveries to a runtime.
enum RuntimeIngress {
    /// The deployment's `WADDLE_PROVIDER_*` environment: the default tenant
    /// without a manifest.
    Deployment,
    /// The secrets the runtime's own tenant manifest names.
    Tenant(Arc<ProviderIngressRegistry>),
}

/// What a tenant's runtime is configured from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModuleSettings {
    /// The catalog's own module configuration (the default tenant without a
    /// manifest).
    Deployment,
    /// The tenant manifest's `extensions.modules`, per enabled plugin.
    Tenant(BTreeMap<PluginId, TenantExtensionModuleSpec>),
}

/// The plugins a tenant runs and what configures them. A runtime serves
/// only while it matches its tenant's current policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantExtensionsPolicy {
    plugins: BTreeSet<PluginId>,
    settings: ModuleSettings,
}

impl TenantExtensionsPolicy {
    /// The plugins the tenant runs.
    pub fn plugins(&self) -> &BTreeSet<PluginId> {
        &self.plugins
    }

    fn none() -> Self {
        Self {
            plugins: BTreeSet::new(),
            settings: ModuleSettings::Tenant(BTreeMap::new()),
        }
    }
}

impl std::fmt::Debug for TenantExtensionRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantExtensionRuntime")
            .field("tenant_id", &self.tenant_id)
            .field("generation", &self.generation)
            .field("plugins", &self.policy.plugins)
            .finish_non_exhaustive()
    }
}

impl TenantExtensionRuntime {
    /// The tenant this runtime belongs to.
    pub fn tenant_id(&self) -> &TenantId {
        &self.tenant_id
    }

    /// The tenant's XMPP account domain, the `tenant_id` of its rows.
    pub fn account_domain(&self) -> &DomainPart {
        &self.account_domain
    }

    /// The tenant's MUC service: the domain of every room this runtime may
    /// act in.
    pub fn muc_domain(&self) -> &DomainPart {
        &self.muc_domain
    }

    /// Whether `room` is a room of this runtime's tenant.
    pub fn serves_room(&self, room: &BareJid) -> bool {
        room.domain().as_str() == self.muc_domain.as_str()
    }

    /// The tenant's extensions service, the owner of its extension PubSub
    /// nodes and the domain of its bots.
    pub fn extensions_service(&self) -> &BareJid {
        &self.extensions_service
    }

    /// The tenant's extension commands.
    pub fn commands(&self) -> &Arc<CommandRegistry> {
        &self.commands
    }

    /// The build generation of this runtime; a rebuild takes a new one.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The plugins this runtime runs.
    pub fn plugins(&self) -> &BTreeSet<PluginId> {
        &self.policy.plugins
    }

    /// The module configurations of this runtime's plugins, as its manager
    /// was built from them. Secret files are listed by path, never by
    /// content.
    pub fn modules(&self) -> &[ExtensionModuleConfig] {
        &self.modules
    }

    /// The provider webhook secrets that verify deliveries to this runtime:
    /// its own tenant's, or `deployment`'s when the runtime is the default
    /// tenant's without a manifest.
    pub(crate) fn provider_ingress<'a>(
        &'a self,
        deployment: &'a Arc<ProviderIngressRegistry>,
    ) -> &'a ProviderIngressRegistry {
        match &self.ingress {
            RuntimeIngress::Deployment => deployment,
            RuntimeIngress::Tenant(registry) => registry,
        }
    }

    /// The tenant's extension manager.
    pub fn manager(&self) -> &Arc<ExtensionManager> {
        &self.manager
    }

    /// Cancelled when this runtime stops serving: its tenant was removed or
    /// it was replaced by a rebuild.
    pub fn live(&self) -> &CancellationToken {
        &self.live
    }
}

/// One tenant as a reconcile pass sees it.
#[derive(Debug, Clone)]
pub struct TenantExtensionsInput {
    pub tenant_id: TenantId,
    pub account_domain: DomainPart,
    pub muc_domain: DomainPart,
    pub extensions_service: BareJid,
    /// The tenant's accepted manifest, `None` when it has none.
    pub manifest: Option<TenantManifestSpec>,
    /// Whether this is the deployment's default tenant.
    pub deployment_default: bool,
}

impl TenantExtensionsInput {
    /// The input for `tenant` as `resolver` serves it now. The default
    /// tenant's extensions service is `default_extensions_service`, the one
    /// the deployment is configured with.
    pub fn from_resolver(
        resolver: &TenantHostResolver,
        tenant: &ResolvedTenant,
        default_extensions_service: &BareJid,
    ) -> Option<Self> {
        let deployment_default = tenant.tenant_id == resolver.fallback_tenant().tenant_id;
        let extensions_service = if deployment_default {
            default_extensions_service.clone()
        } else {
            tenant.service_domains().extensions.parse().ok()?
        };
        Some(Self {
            tenant_id: tenant.tenant_id.clone(),
            account_domain: tenant.xmpp_domain.clone(),
            muc_domain: tenant.muc_domain.clone(),
            extensions_service,
            manifest: resolver.manifest_of(&tenant.tenant_id),
            deployment_default,
        })
    }

    /// Every active tenant of `resolver`.
    pub fn all_from_resolver(
        resolver: &TenantHostResolver,
        default_extensions_service: &BareJid,
    ) -> Vec<Self> {
        resolver
            .active_tenants()
            .iter()
            .filter_map(|tenant| Self::from_resolver(resolver, tenant, default_extensions_service))
            .collect()
    }
}

/// Registers a runtime's extension commands in its own command registry
/// before the runtime serves.
#[async_trait]
pub trait ExtensionCommandInstaller: Send + Sync {
    async fn install(&self, runtime: &TenantExtensionRuntime);
}

/// A tenant whose runtime a reconcile pass changed.
#[derive(Debug, Clone)]
pub struct ChangedTenant {
    pub tenant_id: TenantId,
    pub account_domain: DomainPart,
    /// The tenant's new runtime; `None` when it now has no extensions.
    pub runtime: Option<Arc<TenantExtensionRuntime>>,
}

/// Why a tenant's runtime could not be built.
#[derive(Debug, thiserror::Error)]
#[error("failed to build the extension runtime of tenant {tenant_id}: {source}")]
pub struct TenantRuntimeBuildError {
    pub tenant_id: TenantId,
    #[source]
    pub source: anyhow::Error,
}

struct RuntimeBuilder {
    loader: Arc<ExtensionLoader>,
    catalog: ExtensionConfig,
    signing_root: Vec<u8>,
    secrets_dir: Option<PathBuf>,
    host_tools: Arc<dyn ExtensionHostTools>,
    inference_host: Arc<dyn ExtensionInferenceHost>,
    installer: Arc<dyn ExtensionCommandInstaller>,
}

/// Why a tenant's secret file cannot be used.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TenantSecretFileError {
    #[error(
        "no WADDLE_TENANT_SECRETS_DIR is configured, so tenant manifests may name no secret file"
    )]
    NoSecretsDir,
    #[error("secret file {0:?} is not an absolute path without `.` or `..` components")]
    NotAbsolute(String),
    #[error("secret file {0:?} cannot be resolved")]
    Unresolvable(String),
    #[error("secret file {0:?} is outside this tenant's secrets directory")]
    OutsideTenantDirectory(String),
    #[error("secret file {0:?} cannot be read")]
    Unreadable(String),
    #[error("secret file {0:?} is empty")]
    Empty(String),
}

/// The real path of `path`, a secret file of `tenant_id`: absolute, and
/// after resolving links under `<secrets_dir>/<tenant id>/`. A manifest can
/// therefore never name another tenant's secret.
pub fn resolve_tenant_secret_path(
    secrets_dir: Option<&Path>,
    tenant_id: &TenantId,
    path: &str,
) -> Result<PathBuf, TenantSecretFileError> {
    let root = secrets_dir.ok_or(TenantSecretFileError::NoSecretsDir)?;
    let candidate = Path::new(path);
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(TenantSecretFileError::NotAbsolute(path.to_owned()));
    }
    let tenant_root = std::fs::canonicalize(root.join(tenant_id.as_str()))
        .map_err(|_| TenantSecretFileError::Unresolvable(path.to_owned()))?;
    let resolved = std::fs::canonicalize(candidate)
        .map_err(|_| TenantSecretFileError::Unresolvable(path.to_owned()))?;
    if !resolved.starts_with(&tenant_root) {
        return Err(TenantSecretFileError::OutsideTenantDirectory(
            path.to_owned(),
        ));
    }
    Ok(resolved)
}

/// The trimmed content of `tenant_id`'s secret file `path`.
pub(crate) fn read_tenant_secret(
    secrets_dir: Option<&Path>,
    tenant_id: &TenantId,
    path: &str,
) -> Result<String, TenantSecretFileError> {
    let resolved = resolve_tenant_secret_path(secrets_dir, tenant_id, path)?;
    let secret = std::fs::read_to_string(resolved)
        .map_err(|_| TenantSecretFileError::Unreadable(path.to_owned()))?
        .trim()
        .to_owned();
    if secret.is_empty() {
        return Err(TenantSecretFileError::Empty(path.to_owned()));
    }
    Ok(secret)
}

/// The module configurations `input`'s runtime is built from, out of
/// `catalog`. A tenant with a manifest gets its configuration and secret
/// files from that manifest alone; the catalog's values reach only the
/// default tenant without one.
///
/// # Errors
///
/// Returns an error when a secret file the tenant names is outside its
/// directory of `secrets_dir`, or cannot be read.
pub fn tenant_module_configs(
    catalog: &ExtensionConfig,
    input: &TenantExtensionsInput,
    policy: &TenantExtensionsPolicy,
    secrets_dir: Option<&Path>,
) -> anyhow::Result<Vec<ExtensionModuleConfig>> {
    build_tenant_modules(catalog, input, policy, secrets_dir).map(|(modules, _)| modules)
}

fn build_tenant_modules(
    catalog: &ExtensionConfig,
    input: &TenantExtensionsInput,
    policy: &TenantExtensionsPolicy,
    secrets_dir: Option<&Path>,
) -> anyhow::Result<(Vec<ExtensionModuleConfig>, RuntimeIngress)> {
    let catalog_modules = catalog.modules.iter().filter(|module| {
        policy
            .plugins
            .iter()
            .any(|plugin| plugin.as_str() == module.name)
    });
    let ModuleSettings::Tenant(settings) = &policy.settings else {
        return Ok((
            catalog_modules.cloned().collect(),
            RuntimeIngress::Deployment,
        ));
    };
    let mut ingress = ProviderIngressRegistry::default();
    let mut modules = Vec::new();
    for module in catalog_modules {
        let plugin = PluginId::try_new(module.name.clone())?;
        let spec = settings.get(&plugin).cloned().unwrap_or_default();
        let mut module = module.clone();
        module.config_secret_files = spec
            .config_secret_files
            .iter()
            .map(|(key, path)| {
                resolve_tenant_secret_path(secrets_dir, &input.tenant_id, path)
                    .map(|resolved| (key.clone(), resolved.to_string_lossy().into_owned()))
            })
            .collect::<Result<_, _>>()?;
        module.provider_room_grants =
            tenant_room_grants(&input.muc_domain, &module.name, &spec.provider_room_grants)?;
        module.config = match spec.config {
            serde_json::Value::Null if !module.config_secret_files.is_empty() => {
                serde_json::json!({})
            }
            config => config,
        };
        for (provider, webhook) in &spec.provider_webhooks {
            let secret = read_tenant_secret(secrets_dir, &input.tenant_id, &webhook.secret_file)?;
            let bound = ingress.bind_provider(
                provider,
                plugin.clone(),
                secret,
                ProviderIngressHeaders {
                    event: webhook.event_header.clone(),
                    delivery: webhook.delivery_header.clone(),
                    signature: webhook.signature_header.clone(),
                    signature_prefix: webhook.signature_prefix.clone(),
                },
            );
            if !bound {
                anyhow::bail!(
                    "provider {provider} has a webhook in more than one of the tenant's modules"
                );
            }
        }
        modules.push(module);
    }
    Ok((modules, RuntimeIngress::Tenant(Arc::new(ingress))))
}

/// The rooms a tenant's plugin instance may post into from provider
/// webhooks: each must be a bare room JID on the tenant's own MUC domain, so
/// a manifest can never grant another tenant's room.
fn tenant_room_grants(
    muc_domain: &DomainPart,
    plugin: &str,
    grants: &[String],
) -> anyhow::Result<Vec<String>> {
    grants
        .iter()
        .map(|room| {
            let jid = room.parse::<BareJid>().map_err(|error| {
                anyhow::anyhow!(
                    "providerRoomGrants entry {room:?} of {plugin} is not a bare room JID: {error}"
                )
            })?;
            if jid.node().is_none() || jid.domain().as_str() != muc_domain.as_str() {
                anyhow::bail!(
                    "providerRoomGrants entry {room:?} of {plugin} is not a room on this tenant's MUC domain {muc_domain}"
                );
            }
            Ok(jid.to_string())
        })
        .collect()
}

impl RuntimeBuilder {
    fn catalog_plugins(&self) -> BTreeSet<PluginId> {
        catalog_plugins(&self.catalog)
    }

    async fn build(
        &self,
        input: &TenantExtensionsInput,
        policy: &Arc<TenantExtensionsPolicy>,
        generation: u64,
    ) -> anyhow::Result<TenantExtensionRuntime> {
        let (modules, ingress) =
            build_tenant_modules(&self.catalog, input, policy, self.secrets_dir.as_deref())?;
        let config = ExtensionConfig {
            enabled: true,
            cache_dir: self.catalog.cache_dir.clone(),
            modules: modules.clone(),
        };
        let resource_controller = Arc::new(
            TenantResourceController::new(TenantResourceQuotas::default())
                .map_err(|error| anyhow::anyhow!("invalid tenant quotas: {error}"))?,
        );
        let manager = ExtensionManager::from_config_for_tenant_with_loader(
            &self.loader,
            input.tenant_id.clone(),
            config,
            Arc::clone(&self.host_tools),
            Arc::clone(&self.inference_host),
            resource_controller,
        )
        .await?
        .with_launch_signing_key(tenant_launch_signing_key(
            &self.signing_root,
            &input.tenant_id,
        )?);
        let runtime = TenantExtensionRuntime {
            tenant_id: input.tenant_id.clone(),
            account_domain: input.account_domain.clone(),
            muc_domain: input.muc_domain.clone(),
            extensions_service: input.extensions_service.clone(),
            generation,
            policy: Arc::clone(policy),
            modules,
            ingress,
            manager: Arc::new(manager),
            commands: Arc::new(CommandRegistry::for_tenant(input.tenant_id.clone())),
            live: CancellationToken::new(),
        };
        self.installer.install(&runtime).await;
        Ok(runtime)
    }
}

/// The plugins a catalog lists.
fn catalog_plugins(catalog: &ExtensionConfig) -> BTreeSet<PluginId> {
    if !catalog.enabled {
        return BTreeSet::new();
    }
    catalog
        .modules
        .iter()
        .filter_map(|module| PluginId::try_new(module.name.clone()).ok())
        .collect()
}

/// The launch-signing key of `tenant_id`, derived from the server's
/// session key: a launch token one tenant signed never verifies in another.
pub fn tenant_launch_signing_key(root: &[u8], tenant_id: &TenantId) -> anyhow::Result<[u8; 32]> {
    let hkdf = hkdf::Hkdf::<sha2::Sha256>::new(Some(LAUNCH_SIGNING_SALT), root);
    let mut key = [0_u8; 32];
    hkdf.expand(tenant_id.as_str().as_bytes(), &mut key)
        .map_err(|_| anyhow::anyhow!("launch-signing key derivation failed"))?;
    Ok(key)
}

/// The plugins `input`'s tenant may run out of `catalog`, or the reason its
/// extensions are disabled.
pub fn effective_plugins(
    catalog: &BTreeSet<PluginId>,
    input: &TenantExtensionsInput,
) -> Result<BTreeSet<PluginId>, TenantExtensionsFault> {
    effective_policy(catalog, input).map(|policy| policy.plugins)
}

/// The policy of `input`'s tenant out of `catalog`: its plugins and what
/// configures them, or the reason its extensions are disabled.
pub fn effective_policy(
    catalog: &BTreeSet<PluginId>,
    input: &TenantExtensionsInput,
) -> Result<TenantExtensionsPolicy, TenantExtensionsFault> {
    let Some(manifest) = input.manifest.as_ref() else {
        return Ok(if input.deployment_default {
            TenantExtensionsPolicy {
                plugins: catalog.clone(),
                settings: ModuleSettings::Deployment,
            }
        } else {
            TenantExtensionsPolicy::none()
        });
    };
    let Some(extensions) = manifest.extensions.as_ref() else {
        return Ok(TenantExtensionsPolicy::none());
    };
    let invalid = |error| {
        warn!(tenant_id = %input.tenant_id, %error, "tenant extensions disabled");
        TenantExtensionsFault::InvalidPluginEntry
    };
    let enabled = extensions.enabled_plugin_ids().map_err(invalid)?;
    let mut settings = extensions.module_settings().map_err(invalid)?;
    for plugin in enabled.difference(catalog) {
        warn!(tenant_id = %input.tenant_id, %plugin, "tenant enables a plugin this deployment's catalog does not list; ignoring it");
    }
    let plugins: BTreeSet<PluginId> = enabled.intersection(catalog).cloned().collect();
    // Settings of a plugin the tenant does not run are never applied.
    settings.retain(|plugin, _| plugins.contains(plugin));
    Ok(TenantExtensionsPolicy {
        plugins,
        settings: ModuleSettings::Tenant(settings),
    })
}

/// The policy and runtime that serve `manager` as the runtime of the tenant
/// `input` describes, with commands registered by `installer`.
async fn fixed_runtime(
    input: &TenantExtensionsInput,
    manager: Arc<ExtensionManager>,
    installer: &dyn ExtensionCommandInstaller,
    generation: u64,
) -> (Arc<TenantExtensionsPolicy>, Arc<TenantExtensionRuntime>) {
    let plugins: BTreeSet<PluginId> = manager
        .configured_plugins()
        .map(|(manifest, _)| manifest.id)
        .collect();
    let policy = Arc::new(TenantExtensionsPolicy {
        plugins,
        settings: if input.deployment_default && input.manifest.is_none() {
            ModuleSettings::Deployment
        } else {
            ModuleSettings::Tenant(BTreeMap::new())
        },
    });
    let ingress = match policy.settings {
        ModuleSettings::Deployment => RuntimeIngress::Deployment,
        ModuleSettings::Tenant(_) => {
            RuntimeIngress::Tenant(Arc::new(ProviderIngressRegistry::default()))
        }
    };
    let runtime = TenantExtensionRuntime {
        tenant_id: input.tenant_id.clone(),
        account_domain: input.account_domain.clone(),
        muc_domain: input.muc_domain.clone(),
        extensions_service: input.extensions_service.clone(),
        generation,
        policy: Arc::clone(&policy),
        modules: Vec::new(),
        ingress,
        manager,
        commands: Arc::new(CommandRegistry::for_tenant(input.tenant_id.clone())),
        live: CancellationToken::new(),
    };
    installer.install(&runtime).await;
    (policy, Arc::new(runtime))
}

type RuntimeMap = HashMap<TenantId, Arc<TenantExtensionRuntime>>;
type PolicyMap = HashMap<TenantId, Arc<TenantExtensionsPolicy>>;

/// Every tenant's extension runtime, keyed by tenant.
pub struct TenantExtensions {
    builder: Option<RuntimeBuilder>,
    policies: RwLock<Arc<PolicyMap>>,
    runtimes: RwLock<Arc<RuntimeMap>>,
    generation: AtomicU64,
    reconcile: tokio::sync::Mutex<()>,
    /// Raised whenever a reconcile pass changes a tenant's runtime.
    changes: tokio::sync::watch::Sender<u64>,
}

impl std::fmt::Debug for TenantExtensions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantExtensions")
            .field("runtimes", &self.runtimes_snapshot())
            .finish_non_exhaustive()
    }
}

impl TenantExtensions {
    /// A registry building runtimes from `catalog` with one shared
    /// `loader`, deriving each tenant's launch-signing key from
    /// `signing_root`. It serves no tenant until [`Self::reconcile`].
    pub fn new(
        loader: Arc<ExtensionLoader>,
        catalog: ExtensionConfig,
        signing_root: &[u8],
        host_tools: Arc<dyn ExtensionHostTools>,
        inference_host: Arc<dyn ExtensionInferenceHost>,
        installer: Arc<dyn ExtensionCommandInstaller>,
    ) -> Self {
        Self {
            builder: Some(RuntimeBuilder {
                loader,
                catalog,
                signing_root: signing_root.to_vec(),
                secrets_dir: None,
                host_tools,
                inference_host,
                installer,
            }),
            policies: RwLock::new(Arc::new(HashMap::new())),
            runtimes: RwLock::new(Arc::new(HashMap::new())),
            generation: AtomicU64::new(0),
            reconcile: tokio::sync::Mutex::new(()),
            changes: tokio::sync::watch::channel(0).0,
        }
    }

    /// Let tenant manifests name secret files under `<dir>/<tenant id>/`
    /// (`WADDLE_TENANT_SECRETS_DIR`). Without a directory they name none.
    #[must_use]
    pub fn with_tenant_secrets_dir(mut self, dir: Option<PathBuf>) -> Self {
        if let Some(builder) = self.builder.as_mut() {
            builder.secrets_dir = dir;
        }
        self
    }

    /// A registry serving exactly each `manager` as the runtime of the tenant
    /// its input describes, never rebuilt. For fixtures that load their own
    /// managers; `installer` registers their commands.
    pub async fn fixed(
        tenants: Vec<(TenantExtensionsInput, Arc<ExtensionManager>)>,
        installer: &dyn ExtensionCommandInstaller,
    ) -> Self {
        let mut policies = PolicyMap::new();
        let mut runtimes = RuntimeMap::new();
        for (input, manager) in tenants {
            let (policy, runtime) = fixed_runtime(&input, manager, installer, 1).await;
            policies.insert(input.tenant_id.clone(), policy);
            runtimes.insert(input.tenant_id, runtime);
        }
        Self {
            builder: None,
            policies: RwLock::new(Arc::new(policies)),
            runtimes: RwLock::new(Arc::new(runtimes)),
            generation: AtomicU64::new(1),
            reconcile: tokio::sync::Mutex::new(()),
            changes: tokio::sync::watch::channel(0).0,
        }
    }

    /// Make `manager` the runtime of the tenant `input` describes, or remove
    /// the tenant's runtime when `manager` is `None`, as a reconcile pass
    /// that rebuilt or dropped it would, for suites that follow runtime
    /// changes of a registry built with [`Self::fixed`].
    #[cfg(any(test, feature = "test-support"))]
    pub async fn replace_fixed_tenant(
        &self,
        input: TenantExtensionsInput,
        manager: Option<Arc<ExtensionManager>>,
        installer: &dyn ExtensionCommandInstaller,
    ) {
        let _guard = self.reconcile.lock().await;
        let mut policies = (*self.policies_snapshot()).clone();
        let mut runtimes = (*self.runtimes_snapshot()).clone();
        if let Some(old) = runtimes.remove(&input.tenant_id) {
            old.live.cancel();
        }
        policies.remove(&input.tenant_id);
        if let Some(manager) = manager {
            let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            let (policy, runtime) = fixed_runtime(&input, manager, installer, generation).await;
            policies.insert(input.tenant_id.clone(), policy);
            runtimes.insert(input.tenant_id, runtime);
        }
        if let Ok(mut guard) = self.policies.write() {
            *guard = Arc::new(policies);
        }
        if let Ok(mut guard) = self.runtimes.write() {
            *guard = Arc::new(runtimes);
        }
        self.changes.send_modify(|version| *version += 1);
    }

    /// A registry serving no tenant.
    pub fn none() -> Self {
        Self {
            builder: None,
            policies: RwLock::new(Arc::new(HashMap::new())),
            runtimes: RwLock::new(Arc::new(HashMap::new())),
            generation: AtomicU64::new(0),
            reconcile: tokio::sync::Mutex::new(()),
            changes: tokio::sync::watch::channel(0).0,
        }
    }

    fn policies_snapshot(&self) -> Arc<PolicyMap> {
        self.policies
            .read()
            .map_or_else(|_| Arc::new(HashMap::new()), |guard| Arc::clone(&guard))
    }

    fn runtimes_snapshot(&self) -> Arc<RuntimeMap> {
        self.runtimes
            .read()
            .map_or_else(|_| Arc::new(HashMap::new()), |guard| Arc::clone(&guard))
    }

    /// The runtime of `tenant_id`, or `None` when the tenant has no
    /// extensions or its runtime does not match its current policy.
    pub fn runtime(&self, tenant_id: &TenantId) -> Option<Arc<TenantExtensionRuntime>> {
        let policy = self.policies_snapshot().get(tenant_id).cloned()?;
        let runtime = self.runtimes_snapshot().get(tenant_id).cloned()?;
        (runtime.policy == policy && !runtime.live.is_cancelled()).then_some(runtime)
    }

    /// The manager of `tenant_id`'s runtime.
    pub fn manager(&self, tenant_id: &TenantId) -> Option<Arc<ExtensionManager>> {
        self.runtime(tenant_id)
            .map(|runtime| Arc::clone(runtime.manager()))
    }

    /// Every runtime that serves now.
    pub fn runtimes(&self) -> Vec<Arc<TenantExtensionRuntime>> {
        let policies = self.policies_snapshot();
        self.runtimes_snapshot()
            .values()
            .filter(|runtime| {
                policies
                    .get(&runtime.tenant_id)
                    .is_some_and(|policy| *policy == runtime.policy)
            })
            .cloned()
            .collect()
    }

    /// Bring the runtimes in line with `inputs`, the tenants served now.
    /// Policies are swapped before any runtime is rebuilt. Returns the
    /// tenants whose runtime changed, and the build errors of the tenants
    /// left without one.
    pub async fn reconcile(
        &self,
        inputs: &[TenantExtensionsInput],
    ) -> (Vec<ChangedTenant>, Vec<TenantRuntimeBuildError>) {
        let Some(builder) = self.builder.as_ref() else {
            return (Vec::new(), Vec::new());
        };
        let _guard = self.reconcile.lock().await;
        let catalog = builder.catalog_plugins();

        let mut policies = PolicyMap::new();
        for input in inputs {
            let policy = effective_policy(&catalog, input).unwrap_or_else(|fault| {
                add_tenant_extensions_disabled(fault);
                TenantExtensionsPolicy::none()
            });
            policies.insert(input.tenant_id.clone(), Arc::new(policy));
        }
        if let Ok(mut guard) = self.policies.write() {
            *guard = Arc::new(policies.clone());
        }

        let current = self.runtimes_snapshot();
        let mut next = RuntimeMap::new();
        let mut changed = Vec::new();
        let mut errors = Vec::new();
        for input in inputs {
            let Some(policy) = policies.get(&input.tenant_id) else {
                continue;
            };
            let existing = current.get(&input.tenant_id);
            if let Some(existing) = existing.filter(|existing| existing.policy == *policy) {
                next.insert(input.tenant_id.clone(), Arc::clone(existing));
                continue;
            }
            if policy.plugins.is_empty() {
                if existing.is_some() {
                    changed.push(ChangedTenant {
                        tenant_id: input.tenant_id.clone(),
                        account_domain: input.account_domain.clone(),
                        runtime: None,
                    });
                }
                continue;
            }
            let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            match builder.build(input, policy, generation).await {
                Ok(runtime) => {
                    info!(tenant_id = %input.tenant_id, generation, plugins = ?runtime.policy.plugins, "built tenant extension runtime");
                    let runtime = Arc::new(runtime);
                    next.insert(input.tenant_id.clone(), Arc::clone(&runtime));
                    changed.push(ChangedTenant {
                        tenant_id: input.tenant_id.clone(),
                        account_domain: input.account_domain.clone(),
                        runtime: Some(runtime),
                    });
                }
                Err(source) => {
                    warn!(tenant_id = %input.tenant_id, error = %source, "tenant extensions disabled: runtime failed to load");
                    add_tenant_extensions_disabled(TenantExtensionsFault::LoadFailed);
                    if existing.is_some() {
                        changed.push(ChangedTenant {
                            tenant_id: input.tenant_id.clone(),
                            account_domain: input.account_domain.clone(),
                            runtime: None,
                        });
                    }
                    errors.push(TenantRuntimeBuildError {
                        tenant_id: input.tenant_id.clone(),
                        source,
                    });
                }
            }
        }
        for (tenant_id, runtime) in current.iter() {
            let kept = next
                .get(tenant_id)
                .is_some_and(|next| Arc::ptr_eq(next, runtime));
            if !kept {
                runtime.live.cancel();
                if !inputs.iter().any(|input| input.tenant_id == *tenant_id) {
                    changed.push(ChangedTenant {
                        tenant_id: tenant_id.clone(),
                        account_domain: runtime.account_domain.clone(),
                        runtime: None,
                    });
                }
            }
        }
        if let Ok(mut guard) = self.runtimes.write() {
            *guard = Arc::new(next);
        }
        if !changed.is_empty() {
            self.changes.send_modify(|version| *version += 1);
        }
        (changed, errors)
    }

    /// A receiver raised after every reconcile pass that changed a tenant's
    /// runtime, for a consumer that keeps its own state per runtime.
    pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }
}
