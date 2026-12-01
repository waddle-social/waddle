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
//! - A manifest whose `enabledPlugins` names an invalid plugin id disables
//!   that tenant's extensions, with a warning and
//!   `xmpp.tenancy.extensions.disabled`; the manifest itself stays accepted.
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

use std::collections::{BTreeSet, HashMap};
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
use waddle_extensions::{ExtensionConfig, ExtensionLoader, ExtensionManager, PluginId};
use waddle_xmpp::commands::CommandRegistry;
use waddle_xmpp::telemetry::attributes::TenantExtensionsFault;
use waddle_xmpp::telemetry::reliability::add_tenant_extensions_disabled;

use crate::server::tenancy_bootstrap::TenantManifestSpec;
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
    plugins: BTreeSet<PluginId>,
    manager: Arc<ExtensionManager>,
    /// The tenant's XEP-0050 extension commands, scoped to the tenant.
    commands: Arc<CommandRegistry>,
    live: CancellationToken,
}

impl std::fmt::Debug for TenantExtensionRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantExtensionRuntime")
            .field("tenant_id", &self.tenant_id)
            .field("generation", &self.generation)
            .field("plugins", &self.plugins)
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
        &self.plugins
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
    host_tools: Arc<dyn ExtensionHostTools>,
    inference_host: Arc<dyn ExtensionInferenceHost>,
    installer: Arc<dyn ExtensionCommandInstaller>,
}

impl RuntimeBuilder {
    fn catalog_plugins(&self) -> BTreeSet<PluginId> {
        catalog_plugins(&self.catalog)
    }

    async fn build(
        &self,
        input: &TenantExtensionsInput,
        plugins: &BTreeSet<PluginId>,
        generation: u64,
    ) -> anyhow::Result<TenantExtensionRuntime> {
        let config = ExtensionConfig {
            enabled: true,
            cache_dir: self.catalog.cache_dir.clone(),
            modules: self
                .catalog
                .modules
                .iter()
                .filter(|module| plugins.iter().any(|plugin| plugin.as_str() == module.name))
                .cloned()
                .collect(),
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
            plugins: plugins.clone(),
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
    let Some(manifest) = input.manifest.as_ref() else {
        return Ok(if input.deployment_default {
            catalog.clone()
        } else {
            BTreeSet::new()
        });
    };
    let Some(extensions) = manifest.extensions.as_ref() else {
        return Ok(BTreeSet::new());
    };
    let enabled = extensions.enabled_plugin_ids().map_err(|error| {
        warn!(tenant_id = %input.tenant_id, %error, "tenant extensions disabled");
        TenantExtensionsFault::InvalidPluginEntry
    })?;
    for plugin in enabled.difference(catalog) {
        warn!(tenant_id = %input.tenant_id, %plugin, "tenant enables a plugin this deployment's catalog does not list; ignoring it");
    }
    Ok(enabled.intersection(catalog).cloned().collect())
}

type RuntimeMap = HashMap<TenantId, Arc<TenantExtensionRuntime>>;
type PolicyMap = HashMap<TenantId, Arc<BTreeSet<PluginId>>>;

/// Every tenant's extension runtime, keyed by tenant.
pub struct TenantExtensions {
    builder: Option<RuntimeBuilder>,
    policies: RwLock<Arc<PolicyMap>>,
    runtimes: RwLock<Arc<RuntimeMap>>,
    generation: AtomicU64,
    reconcile: tokio::sync::Mutex<()>,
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
                host_tools,
                inference_host,
                installer,
            }),
            policies: RwLock::new(Arc::new(HashMap::new())),
            runtimes: RwLock::new(Arc::new(HashMap::new())),
            generation: AtomicU64::new(0),
            reconcile: tokio::sync::Mutex::new(()),
        }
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
            let plugins: BTreeSet<PluginId> = manager
                .configured_plugins()
                .map(|(manifest, _)| manifest.id)
                .collect();
            let runtime = TenantExtensionRuntime {
                tenant_id: input.tenant_id.clone(),
                account_domain: input.account_domain.clone(),
                muc_domain: input.muc_domain.clone(),
                extensions_service: input.extensions_service.clone(),
                generation: 1,
                plugins: plugins.clone(),
                manager,
                commands: Arc::new(CommandRegistry::for_tenant(input.tenant_id.clone())),
                live: CancellationToken::new(),
            };
            installer.install(&runtime).await;
            policies.insert(input.tenant_id.clone(), Arc::new(plugins));
            runtimes.insert(input.tenant_id, Arc::new(runtime));
        }
        Self {
            builder: None,
            policies: RwLock::new(Arc::new(policies)),
            runtimes: RwLock::new(Arc::new(runtimes)),
            generation: AtomicU64::new(1),
            reconcile: tokio::sync::Mutex::new(()),
        }
    }

    /// A registry serving no tenant.
    pub fn none() -> Self {
        Self {
            builder: None,
            policies: RwLock::new(Arc::new(HashMap::new())),
            runtimes: RwLock::new(Arc::new(HashMap::new())),
            generation: AtomicU64::new(0),
            reconcile: tokio::sync::Mutex::new(()),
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
        (runtime.plugins == *policy && !runtime.live.is_cancelled()).then_some(runtime)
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
                    .is_some_and(|policy| **policy == runtime.plugins)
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
            let plugins = effective_plugins(&catalog, input).unwrap_or_else(|fault| {
                add_tenant_extensions_disabled(fault);
                BTreeSet::new()
            });
            policies.insert(input.tenant_id.clone(), Arc::new(plugins));
        }
        if let Ok(mut guard) = self.policies.write() {
            *guard = Arc::new(policies.clone());
        }

        let current = self.runtimes_snapshot();
        let mut next = RuntimeMap::new();
        let mut changed = Vec::new();
        let mut errors = Vec::new();
        for input in inputs {
            let Some(plugins) = policies.get(&input.tenant_id) else {
                continue;
            };
            let existing = current.get(&input.tenant_id);
            if let Some(existing) = existing.filter(|existing| existing.plugins == **plugins) {
                next.insert(input.tenant_id.clone(), Arc::clone(existing));
                continue;
            }
            if plugins.is_empty() {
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
            match builder.build(input, plugins, generation).await {
                Ok(runtime) => {
                    info!(tenant_id = %input.tenant_id, generation, plugins = ?runtime.plugins, "built tenant extension runtime");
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
        (changed, errors)
    }
}
