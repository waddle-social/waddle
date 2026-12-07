//! Production orchestration of tenant-local call binding authorities.
//!
//! The routing table is a proposal for new calls, never the authority for an
//! incumbent call. Each authority commits its selection/binding in the owning
//! tenant's own database. Retained endpoints are reconstructed from their
//! persisted nonsecret descriptors and credential files; failure to reconstruct
//! one reserves an unavailable route instead of choosing today's provider.

use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use dashmap::DashMap;
use jid::DomainPart;
use tokio::sync::Mutex;
use waddle_broker_core::identity::TenantId;
use waddle_sfu::{CallId, CallRoomOwner, RoomSid, SfuRouter, TenantSfu, WebsocketUrl};

use crate::call_binding::{
    BindingEndReason, BindingId, CallBinding, CallBindingError, CallBindingStore,
    ProviderDescriptor, ProviderKind, ProviderState,
};
use crate::call_binding_authority::{CallBindingAuthority, CallBindingAuthorityError};
use crate::call_teardown_outbox::{CallTeardownOutboxStore, CallTeardownPersistenceSupervisor};
use crate::server::tenancy_bootstrap::TenantSfuSpec;
use crate::server::tenant_routing::{
    ResolvedTenant, TenantHostError, TenantHostResolver, TenantRoutingTable,
};
use crate::server::tenant_services::TenantServices;
use crate::server::tenant_sfu::{
    sfu_config_from_spec, validate_sfu_endpoint, DedicatedSfu, InvalidTenantSfu,
    TenantSfuEnvironment,
};
use crate::server::AppState;

/// Poll as well as listening for explicit manifest publications: another
/// replica can accept or end calls without changing our routing table.
const REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const MEDIA_RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_DRAIN_MAX_SECS: u64 = 3600;
const RETAINED_SHARED_FILE: &str = "WADDLE_RETAINED_SHARED_SFUS_FILE";
const DRAIN_MAX_ENV: &str = "WADDLE_SFU_DRAIN_MAX_SECS";

#[derive(Debug, thiserror::Error)]
pub enum CallBindingManagerError {
    #[error(transparent)]
    Authority(#[from] CallBindingAuthorityError),
    #[error(transparent)]
    Store(#[from] CallBindingError),
    #[error(transparent)]
    Routing(#[from] TenantHostError),
    #[error(transparent)]
    Provider(#[from] InvalidTenantSfu),
    #[error("the call belongs to no served tenant")]
    UnknownOwner,
    #[error("the owning tenant has no available tenant-local database")]
    OwnerStorageUnavailable,
    #[error("the call's configured SFU is unavailable")]
    ProviderUnavailable,
    #[error("the call has no active durable binding")]
    NoBinding,
    #[error("the accepted tenant configuration changed during call admission; retry")]
    ConfigurationChanged,
    #[error("call binding runtime has been shut down")]
    Stopped,
}

/// Deployment-controlled historical shared SFU credentials. The configuration
/// file holds only the same nonsecret fields/file names as a dedicated SFU
/// manifest; secrets live in a sibling `shared/` directory. No tenant can set
/// this environment variable or use those file references in its manifest.
///
/// Unlike the current shared SFU, none of these providers is a candidate for
/// new calls. Handles are reused even if secret files are momentarily absent.
pub(crate) struct RetainedSharedSfus {
    specs: Vec<TenantSfuSpec>,
    environment: TenantSfuEnvironment,
    handles: std::sync::Mutex<Vec<Arc<DedicatedSfu>>>,
}

impl RetainedSharedSfus {
    #[cfg(any(test, feature = "test-support"))]
    fn empty() -> Self {
        Self {
            specs: Vec::new(),
            environment: TenantSfuEnvironment::new(None),
            handles: std::sync::Mutex::new(Vec::new()),
        }
    }
    pub(crate) fn from_env(resolver: &TenantHostResolver) -> anyhow::Result<Self> {
        let (root, specs) = match std::env::var_os(RETAINED_SHARED_FILE) {
            Some(path) => {
                let path = PathBuf::from(path);
                if !path.is_absolute() {
                    anyhow::bail!("{RETAINED_SHARED_FILE} must be an absolute path");
                }
                let root = path
                    .parent()
                    .ok_or_else(|| {
                        anyhow::anyhow!("{RETAINED_SHARED_FILE} has no parent directory")
                    })?
                    .to_path_buf();
                let contents = std::fs::read(&path).map_err(|error| {
                    anyhow::anyhow!("cannot read {RETAINED_SHARED_FILE}: {error}")
                })?;
                // Do not echo candidate JSON or serde's input values into logs.
                let specs =
                    serde_json::from_slice::<Vec<TenantSfuSpec>>(&contents).map_err(|_| {
                        anyhow::anyhow!(
                            "invalid retained shared SFU configuration in {RETAINED_SHARED_FILE}"
                        )
                    })?;
                (Some(root), specs)
            }
            None => (None, Vec::new()),
        };
        let mut endpoints = Vec::new();
        for spec in &specs {
            let endpoint = validate_sfu_endpoint(&spec.ws_url, true)?;
            if endpoints.contains(&endpoint) {
                anyhow::bail!("duplicate retained shared SFU endpoint in {RETAINED_SHARED_FILE}");
            }
            endpoints.push(endpoint);
        }
        let retained = Self {
            specs,
            environment: TenantSfuEnvironment::new(root),
            handles: std::sync::Mutex::new(Vec::new()),
        };
        retained.refresh(resolver);
        Ok(retained)
    }

    fn refresh(&self, resolver: &TenantHostResolver) {
        let Ok(mut handles) = self.handles.lock() else {
            return;
        };
        let Ok(scope) = TenantId::parse("shared") else {
            return;
        };
        for spec in &self.specs {
            let config = match sfu_config_from_spec(&self.environment, &scope, spec) {
                Ok(config) => config,
                Err(error) => {
                    tracing::warn!(%error, "retained shared SFU credentials unavailable; keeping any loaded handle");
                    continue;
                }
            };
            let index = handles
                .iter()
                .position(|handle| handle.sfu.service.ws_url() == &config.ws_url);
            let previous = index.map(|index| &handles[index]);
            match resolver.build_retained_sfu(config, previous) {
                Ok(handle) => {
                    handle.activate();
                    if let Some(index) = index {
                        handles[index] = handle;
                    } else {
                        handles.push(handle);
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not construct retained shared SFU handle")
                }
            }
        }
    }

    pub(crate) fn anchor(&self) -> Option<Arc<TenantSfu>> {
        self.handles
            .lock()
            .ok()?
            .first()
            .map(|handle| Arc::clone(&handle.sfu))
    }

    fn for_endpoint(&self, endpoint: &WebsocketUrl) -> Option<Arc<TenantSfu>> {
        self.handles
            .lock()
            .ok()?
            .iter()
            .find(|handle| handle.sfu.service.ws_url() == endpoint)
            .map(|handle| Arc::clone(&handle.sfu))
    }
}

/// Install the production manager over a fixture's real tenant databases,
/// without reading deployment environment variables or starting background
/// work. Tests drive refresh and drain passes explicitly.
#[cfg(any(test, feature = "test-support"))]
pub async fn install_call_binding_manager_for_test(
    state: &Arc<AppState>,
    router: Arc<SfuRouter>,
    shared: Option<(ProviderDescriptor, Arc<TenantSfu>)>,
    drain_max: Duration,
) -> anyhow::Result<Arc<CallBindingManager>> {
    let manager = Arc::new(CallBindingManager::new(
        state,
        router,
        shared,
        RetainedSharedSfus::empty(),
        drain_max,
    )?);
    state.install_call_binding_manager(Arc::clone(&manager))?;
    manager.refresh().await?;
    Ok(manager)
}

pub(crate) fn drain_max_from_env() -> anyhow::Result<Duration> {
    let seconds = match std::env::var(DRAIN_MAX_ENV) {
        Ok(value) => value.parse::<u64>().map_err(|_| {
            anyhow::anyhow!("{DRAIN_MAX_ENV} must be a nonnegative number of seconds")
        })?,
        Err(std::env::VarError::NotPresent) => DEFAULT_DRAIN_MAX_SECS,
        Err(_) => anyhow::bail!("{DRAIN_MAX_ENV} must be a nonnegative number of seconds"),
    };
    if i64::try_from(Duration::from_secs(seconds).as_millis()).is_err() {
        anyhow::bail!("{DRAIN_MAX_ENV} exceeds the supported time range");
    }
    Ok(Duration::from_secs(seconds))
}

struct TenantBindingEntry {
    account_domain: DomainPart,
    muc_domain: Option<DomainPart>,
    // A removed tenant's binding authority may still need to finish a drain;
    // do not retain all unrelated service/actor handles merely to do so.
    services: Weak<TenantServices>,
    outbox: Arc<CallTeardownOutboxStore>,
    persistence: CallTeardownPersistenceSupervisor,
    persistence_stop: tokio_util::sync::CancellationToken,
    deliveries: Arc<crate::server::routes::webhook_delivery::DatabaseWebhookDeliveryStore>,
    store: CallBindingStore,
    authority: Arc<CallBindingAuthority>,
    selection: Mutex<TenantSelection>,
}

impl Drop for TenantBindingEntry {
    fn drop(&mut self) {
        self.persistence_stop.cancel();
    }
}

#[derive(Default)]
struct TenantSelection {
    // None means this local runtime has not observed a proposal yet. An
    // unchanged local manifest must NOT continuously overwrite a newer
    // durable selection made by another replica.
    published: Option<Option<ProviderDescriptor>>,
    /// An initial stale boot may observe a provider already draining in the
    /// durable store. Do not reactivate it without an observed endpoint
    /// transition in this process.
    suppressed: bool,
    dedicated: Vec<Arc<DedicatedSfu>>,
}

impl TenantSelection {
    fn dedicated_index(&self, endpoint: &WebsocketUrl) -> Option<usize> {
        self.dedicated
            .iter()
            .position(|provider| provider.sfu.service.ws_url() == endpoint)
    }

    fn cache_dedicated(&mut self, provider: Arc<DedicatedSfu>) {
        if let Some(index) = self.dedicated_index(provider.sfu.service.ws_url()) {
            self.dedicated[index] = provider;
        } else {
            self.dedicated.push(provider);
        }
    }
}

pub struct CallBindingManager {
    app_state: Weak<AppState>,
    router: Arc<SfuRouter>,
    current_shared: Option<(ProviderDescriptor, Arc<TenantSfu>)>,
    retained_shared: RetainedSharedSfus,
    drain_max_ms: i64,
    entries: DashMap<TenantId, Arc<TenantBindingEntry>>,
}

impl CallBindingManager {
    pub(crate) fn new(
        state: &Arc<AppState>,
        router: Arc<SfuRouter>,
        current_shared: Option<(ProviderDescriptor, Arc<TenantSfu>)>,
        retained_shared: RetainedSharedSfus,
        drain_max: Duration,
    ) -> anyhow::Result<Self> {
        let drain_max_ms = i64::try_from(drain_max.as_millis())?;
        router.require_durable_binding();
        router.set_shared_accepting(current_shared.is_some());
        Ok(Self {
            app_state: Arc::downgrade(state),
            router,
            current_shared,
            retained_shared,
            drain_max_ms,
            entries: DashMap::new(),
        })
    }

    pub fn router(&self) -> &Arc<SfuRouter> {
        &self.router
    }

    /// A connection's tenant snapshot may predate a live manifest change.
    /// Admission policy is always the current owning tenant's policy, not
    /// the snapshot the caller authenticated with.
    pub fn current_owner_policy(
        &self,
        call_id: &CallId,
    ) -> Result<(DomainPart, waddle_sfu::TenantCallsPolicy), CallBindingManagerError> {
        let state = self.state()?;
        let table = state.tenant_resolver.snapshot()?;
        let tenant = self
            .active_owner(&state, &table, call_id)
            .ok_or(CallBindingManagerError::UnknownOwner)?;
        Ok((tenant.xmpp_domain, tenant.calls))
    }

    fn state(&self) -> Result<Arc<AppState>, CallBindingManagerError> {
        self.app_state
            .upgrade()
            .ok_or(CallBindingManagerError::Stopped)
    }

    fn entry(
        &self,
        state: &AppState,
        tenant: &ResolvedTenant,
    ) -> Result<Arc<TenantBindingEntry>, CallBindingManagerError> {
        if state
            .tenant_resolver
            .active_tenant(&tenant.tenant_id)
            .is_none()
        {
            return Err(CallBindingManagerError::UnknownOwner);
        }
        let runtime = state
            .tenant_runtime(&tenant.tenant_id)
            .ok_or(CallBindingManagerError::OwnerStorageUnavailable)?;
        let services = runtime
            .own_services()
            .ok_or(CallBindingManagerError::OwnerStorageUnavailable)?;
        let muc = (!tenant.identity_only).then(|| tenant.muc_domain.clone());
        let entry = self
            .entries
            .entry(tenant.tenant_id.clone())
            .or_insert_with(|| {
                let persistence_stop = tokio_util::sync::CancellationToken::new();
                Arc::new(TenantBindingEntry {
                    account_domain: tenant.xmpp_domain.clone(),
                    muc_domain: muc.clone(),
                    services: Arc::downgrade(services),
                    outbox: Arc::clone(&services.call_teardown_outbox),
                    persistence: CallTeardownPersistenceSupervisor::new_cancellable(
                        Arc::clone(&services.call_teardown_outbox),
                        tokio::runtime::Handle::current(),
                        persistence_stop.clone(),
                    ),
                    persistence_stop,
                    deliveries: Arc::clone(runtime.webhook_deliveries()),
                    store: services.call_bindings.clone(),
                    authority: Arc::new(CallBindingAuthority::new(
                        services.db.global().clone(),
                        Arc::clone(&self.router),
                        tenant.xmpp_domain.clone(),
                        muc.clone(),
                    )),
                    selection: Mutex::new(TenantSelection::default()),
                })
            });
        if entry.account_domain != tenant.xmpp_domain
            || entry.muc_domain != muc
            || !entry
                .services
                .upgrade()
                .is_some_and(|previous| Arc::ptr_eq(&previous, services))
        {
            return Err(CallBindingManagerError::OwnerStorageUnavailable);
        }
        Ok(Arc::clone(entry.value()))
    }

    fn matches(tenant: &ResolvedTenant, owner: &CallRoomOwner) -> bool {
        match owner {
            CallRoomOwner::MucRoom(room) => {
                !tenant.identity_only && tenant.muc_domain.as_str() == room.domain().as_str()
            }
            CallRoomOwner::Initiator(account) => {
                tenant.xmpp_domain.as_str() == account.domain().as_str()
            }
        }
    }

    fn active_owner(
        &self,
        state: &AppState,
        table: &TenantRoutingTable,
        call_id: &CallId,
    ) -> Option<ResolvedTenant> {
        let owner = CallRoomOwner::parse(call_id.as_str())?;
        // Do not use the single-tenant resolver's permissive fallback here.
        table
            .served_tenants(&state.tenant_resolver.fallback_tenant())
            .into_iter()
            .find(|tenant| Self::matches(tenant, &owner))
    }

    fn existing_entry(&self, call_id: &CallId) -> Option<(TenantId, Arc<TenantBindingEntry>)> {
        let owner = CallRoomOwner::parse(call_id.as_str())?;
        self.entries.iter().find_map(|entry| {
            let matches = match &owner {
                CallRoomOwner::MucRoom(room) => entry
                    .muc_domain
                    .as_ref()
                    .is_some_and(|domain| domain.as_str() == room.domain().as_str()),
                CallRoomOwner::Initiator(account) => {
                    entry.account_domain.as_str() == account.domain().as_str()
                }
            };
            matches.then(|| (entry.key().clone(), Arc::clone(entry.value())))
        })
    }

    fn shared_for_endpoint(&self, endpoint: &WebsocketUrl) -> Option<Arc<TenantSfu>> {
        self.current_shared
            .as_ref()
            .filter(|(descriptor, _)| descriptor.endpoint() == endpoint)
            .map(|(_, provider)| Arc::clone(provider))
            .or_else(|| self.retained_shared.for_endpoint(endpoint))
    }

    /// Select the desired provider only from the accepted tenant snapshot.
    /// Reusing a previously draining endpoint must also reuse its registry,
    /// even when the routing resolver has constructed a different handle.
    async fn sync_selection(
        &self,
        resolver: &TenantHostResolver,
        table: &Arc<TenantRoutingTable>,
        tenant: &ResolvedTenant,
        entry: &TenantBindingEntry,
    ) -> Result<(), CallBindingManagerError> {
        let mut selection = entry.selection.lock().await;
        let configured = if tenant.calls.enabled {
            table.configured_sfu(&tenant.tenant_id)
        } else {
            None
        };
        let descriptor = if !tenant.calls.enabled {
            None
        } else if let Some((spec, _)) = configured {
            Some(ProviderDescriptor::dedicated(spec)?)
        } else {
            self.current_shared
                .as_ref()
                .map(|(descriptor, _)| descriptor.clone())
        };
        let changed = selection.published.as_ref() != Some(&descriptor);
        let transition = match (&selection.published, &descriptor) {
            (Some(Some(previous)), Some(next)) => previous.endpoint() != next.endpoint(),
            (Some(None), Some(_)) => true,
            _ => false,
        };
        if changed {
            if let Some(descriptor) = &descriptor {
                // Manifests have no cross-replica monotonic generation. A
                // newly started node could still be on the old manifest; never
                // re-accept a provider known to be draining/retired solely
                // because it booted, or because its key rotated in place.
                let previously_nonaccepting = entry.store.providers().await?.iter().any(|record| {
                    record.descriptor.endpoint() == descriptor.endpoint()
                        && record.state != ProviderState::Accepting
                });
                if previously_nonaccepting && !transition {
                    selection.published = Some(Some(descriptor.clone()));
                    selection.suppressed = true;
                    tracing::warn!(tenant_id=%tenant.tenant_id, "retaining durable SFU selection rather than reactivating a known non-accepting endpoint without an observed manifest transition");
                    return Ok(());
                }
            }
        } else if selection.suppressed {
            return Ok(());
        }
        let mut staged = None;
        let desired = if !tenant.calls.enabled {
            None
        } else if let Some((_, configured)) = configured {
            let descriptor = descriptor
                .clone()
                .ok_or(CallBindingManagerError::ProviderUnavailable)?;
            let configured = configured.ok_or(CallBindingManagerError::ProviderUnavailable)?;
            let provider = if let Some(index) = selection.dedicated_index(descriptor.endpoint()) {
                let retained = &selection.dedicated[index];
                if Arc::ptr_eq(&retained.sfu, &configured.sfu) {
                    Arc::clone(configured)
                } else {
                    resolver
                        .build_retained_sfu(configured.accepted_config().clone(), Some(retained))?
                }
            } else {
                Arc::clone(configured)
            };
            staged = Some(Arc::clone(&provider));
            Some((descriptor, Arc::clone(&provider.sfu)))
        } else {
            self.current_shared.clone()
        };
        if changed {
            if !Arc::ptr_eq(table, &resolver.snapshot()?) {
                return Err(CallBindingManagerError::ConfigurationChanged);
            }
            let now = crate::time::now_ms();
            entry
                .authority
                .select_current(
                    desired
                        .as_ref()
                        .map(|(descriptor, provider)| (descriptor, Arc::clone(provider))),
                    now,
                    now.saturating_add(self.drain_max_ms),
                )
                .await?;
            selection.published = Some(descriptor);
            selection.suppressed = false;
        }
        if let Some(provider) = staged {
            provider.activate();
            selection.cache_dedicated(provider);
        }
        Ok(())
    }

    async fn recover_entry(
        &self,
        resolver: &TenantHostResolver,
        tenant_id: &TenantId,
        entry: &TenantBindingEntry,
    ) -> Result<(), CallBindingManagerError> {
        let mut selection = entry.selection.lock().await;
        // Historical handles, including still-live predecessors, are kept
        // independently of the tenant routing table. Reread their own
        // persisted references; keep the handle on a transient file failure.
        let records = entry.store.providers().await?;
        selection.dedicated.retain(|handle| {
            records.iter().any(|record| {
                record.state != ProviderState::Retired
                    && record.descriptor.endpoint() == handle.sfu.service.ws_url()
            })
        });
        for record in records {
            if record.state == ProviderState::Retired
                || record.descriptor.kind() != ProviderKind::Dedicated
            {
                continue;
            }
            let Some(spec) = record.descriptor.dedicated_spec() else {
                continue;
            };
            let index = selection.dedicated_index(record.descriptor.endpoint());
            let previous = index.map(|index| &selection.dedicated[index]);
            match resolver.load_retained_dedicated_sfu(tenant_id, spec, previous) {
                Ok(handle) => {
                    handle.activate();
                    selection.cache_dedicated(handle);
                }
                Err(error) => {
                    tracing::warn!(%tenant_id, %error, "retained dedicated SFU unavailable; no fallback is permitted")
                }
            }
        }
        entry
            .authority
            .recover(|record| match record.descriptor.kind() {
                ProviderKind::Shared => self.shared_for_endpoint(record.descriptor.endpoint()),
                ProviderKind::Dedicated => selection
                    .dedicated_index(record.descriptor.endpoint())
                    .map(|index| Arc::clone(&selection.dedicated[index].sfu)),
            })
            .await?;
        Ok(())
    }

    /// Initial recovery and periodic projection reconciliation across replicas.
    /// Never use a deployment database when the owner has no own services.
    pub async fn refresh(&self) -> Result<(), CallBindingManagerError> {
        let state = self.state()?;
        let resolver = &state.tenant_resolver;
        self.retained_shared.refresh(resolver);
        let table = resolver.snapshot()?;
        let tenants = table.served_tenants(&resolver.fallback_tenant());
        let mut first_error = None;
        for tenant in &tenants {
            let result = async {
                let entry = self.entry(&state, tenant)?;
                self.sync_selection(resolver, &table, tenant, &entry)
                    .await?;
                self.recover_entry(resolver, &tenant.tenant_id, &entry)
                    .await
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(tenant_id=%tenant.tenant_id, %error, "call binding recovery failed");
                first_error.get_or_insert(error);
            }
        }
        // Whole-tenant eviction/purge is an existing storage operation,
        // distinct from replacing or disabling a serving tenant's SFU.
        // Do not keep a database owner alive after tenant eviction.
        let inactive: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| {
                !tenants
                    .iter()
                    .any(|tenant| &tenant.tenant_id == entry.key())
            })
            .map(|entry| (entry.key().clone(), Arc::clone(entry.value())))
            .collect();
        for (tenant_id, _) in inactive {
            if resolver.active_tenant(&tenant_id).is_none() {
                self.detach_tenant(&tenant_id).await;
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub async fn admit(
        &self,
        call_id: &CallId,
        allow_new: bool,
    ) -> Result<CallBinding, CallBindingManagerError> {
        let state = self.state()?;
        let resolver = &state.tenant_resolver;
        let table = resolver.snapshot()?;
        let tenant = self
            .active_owner(&state, &table, call_id)
            .ok_or(CallBindingManagerError::UnknownOwner)?;
        let entry = self.entry(&state, &tenant)?;
        self.sync_selection(resolver, &table, &tenant, &entry)
            .await?;
        let admit = || async {
            let now = crate::time::now_ms();
            if allow_new {
                entry
                    .authority
                    .bind_authorized(call_id, now)
                    .await
                    .map(Some)
            } else {
                entry.authority.admit_existing(call_id, now).await
            }
        };
        let binding = match admit().await {
            Err(CallBindingAuthorityError::ProviderUnavailable) => {
                self.recover_entry(resolver, &tenant.tenant_id, &entry)
                    .await?;
                admit().await?
            }
            other => other?,
        };
        binding.ok_or(CallBindingManagerError::NoBinding)
    }

    /// Continue an already observed binding without ever creating or
    /// refreshing a different incarnation if it ended during authorization.
    pub async fn admit_exact(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
    ) -> Result<CallBinding, CallBindingManagerError> {
        let state = self.state()?;
        let resolver = &state.tenant_resolver;
        let table = resolver.snapshot()?;
        let tenant = self
            .active_owner(&state, &table, call_id)
            .ok_or(CallBindingManagerError::UnknownOwner)?;
        let entry = self.entry(&state, &tenant)?;
        self.sync_selection(resolver, &table, &tenant, &entry)
            .await?;
        let admit = || {
            entry
                .authority
                .admit_exact(call_id, binding_id, crate::time::now_ms())
        };
        let binding = match admit().await {
            Err(CallBindingAuthorityError::ProviderUnavailable) => {
                self.recover_entry(resolver, &tenant.tenant_id, &entry)
                    .await?;
                admit().await?
            }
            other => other?,
        };
        binding.ok_or(CallBindingManagerError::NoBinding)
    }

    /// Final authorized token publication must remain within the exact
    /// tenant database transaction, not only a process-local router lock.
    /// An end/rebind on another replica cannot overtake these events before
    /// they are committed and returned to signaling.
    pub async fn publish<T: Send>(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
        apply: impl FnOnce(Arc<dyn waddle_sfu::SfuService>) -> Option<T> + Send,
    ) -> Result<Option<T>, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok(entry
            .authority
            .publish(call_id, binding_id, crate::time::now_ms(), || {
                self.router
                    .with_binding_service(call_id, binding_id, apply)
                    .flatten()
            })
            .await?)
    }

    fn entry_for_existing(
        &self,
        state: &AppState,
        call_id: &CallId,
    ) -> Result<(TenantId, Arc<TenantBindingEntry>), CallBindingManagerError> {
        let table = state.tenant_resolver.snapshot()?;
        if let Some(tenant) = self.active_owner(state, &table, call_id) {
            let entry = self.entry(state, &tenant)?;
            return Ok((tenant.tenant_id, entry));
        }
        self.existing_entry(call_id)
            .ok_or(CallBindingManagerError::UnknownOwner)
    }

    pub async fn resolve_existing(
        &self,
        call_id: &CallId,
    ) -> Result<Option<CallBinding>, CallBindingManagerError> {
        let state = self.state()?;
        let (tenant_id, entry) = self.entry_for_existing(&state, call_id)?;
        match entry.authority.resolve_existing(call_id).await {
            Err(CallBindingAuthorityError::ProviderUnavailable) => {
                self.recover_entry(&state.tenant_resolver, &tenant_id, &entry)
                    .await?;
                Ok(entry.authority.resolve_existing(call_id).await?)
            }
            other => Ok(other?),
        }
    }

    pub async fn binding(
        &self,
        call_id: &CallId,
        id: BindingId,
    ) -> Result<Option<CallBinding>, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok(entry.authority.binding(call_id, id).await?)
    }

    /// Execute a delayed provider operation with the tenant's durable
    /// incarnation held across the bounded admin RPC. A reused call name
    /// cannot become a new binding while this operation is in flight.
    pub async fn execute_teardown(
        &self,
        intent: &waddle_sfu::CallTeardownIntentLite,
    ) -> Result<waddle_sfu::TeardownExecution, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &intent.call_id)?;
        Ok(entry.authority.execute_teardown(intent).await?)
    }

    pub async fn end_confirmed(
        &self,
        binding: &CallBinding,
        reason: BindingEndReason,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry
            .authority
            .end_confirmed(binding, crate::time::now_ms(), reason)
            .await?)
    }

    pub async fn observe_room(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
        room_sid: &RoomSid,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok(entry
            .authority
            .observe_room(call_id, binding_id, room_sid)
            .await?)
    }

    pub async fn end_observed_room(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
        room_sid: &RoomSid,
        expected_last_admitted_at_ms: i64,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok(entry
            .authority
            .end_observed_room(
                call_id,
                binding_id,
                room_sid,
                expected_last_admitted_at_ms,
                crate::time::now_ms(),
            )
            .await?)
    }

    /// Teardown producers use only the owning tenant's outbox.
    pub fn binding_outbox(&self, call_id: &CallId) -> Option<Arc<CallTeardownOutboxStore>> {
        let state = self.state().ok()?;
        let table = state.tenant_resolver.snapshot().ok()?;
        if let Some(tenant) = self.active_owner(&state, &table, call_id) {
            let runtime = state.tenant_runtime(&tenant.tenant_id)?;
            return Some(Arc::clone(&runtime.own_services()?.call_teardown_outbox));
        }
        self.existing_entry(call_id)
            .map(|(_, entry)| Arc::clone(&entry.outbox))
    }

    pub(crate) fn binding_persistence(
        &self,
        call_id: &CallId,
    ) -> Option<CallTeardownPersistenceSupervisor> {
        self.existing_entry(call_id)
            .map(|(_, entry)| entry.persistence.clone())
    }

    pub(crate) fn binding_webhook_deliveries(
        &self,
        call_id: &CallId,
    ) -> Option<(
        TenantId,
        Arc<crate::server::routes::webhook_delivery::DatabaseWebhookDeliveryStore>,
    )> {
        let state = self.state().ok()?;
        let table = state.tenant_resolver.snapshot().ok()?;
        if let Some(tenant) = self.active_owner(&state, &table, call_id) {
            let runtime = state.tenant_runtime(&tenant.tenant_id)?;
            return Some((tenant.tenant_id, Arc::clone(runtime.webhook_deliveries())));
        }
        self.existing_entry(call_id)
            .map(|(tenant_id, entry)| (tenant_id, Arc::clone(&entry.deliveries)))
    }

    pub async fn authorities(&self) -> Vec<(TenantId, Arc<CallBindingAuthority>)> {
        self.entries
            .iter()
            .map(|entry| (entry.key().clone(), Arc::clone(&entry.authority)))
            .collect()
    }

    /// Whole-tenant storage eviction closes this runtime projection. The
    /// authority fence joins any local in-flight publication and removes its
    /// exact cached routes before the storage owner is released. Existing
    /// durable rows remain available on an ordinary eviction; only the
    /// separate, explicit tenant purge may remove them.
    pub(crate) async fn detach_tenant(&self, tenant_id: &TenantId) {
        if let Some((_, entry)) = self.entries.remove(tenant_id) {
            let _selection = entry.selection.lock().await;
            entry.persistence_stop.cancel();
            entry.authority.detach().await;
        }
    }

    /// Initial refresh must have completed before spawning this loop. The
    /// weak references allow HTTP lifecycle shutdown to reclaim the runtime.
    pub(crate) fn spawn(manager: &Arc<Self>, stop: tokio_util::sync::CancellationToken) {
        let weak = Arc::downgrade(manager);
        let Ok(state) = manager.state() else {
            return;
        };
        let mut updates = state.tenant_resolver.subscribe_table_updates();
        drop(state);
        let mut tick = tokio::time::interval(REFRESH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut media_tick = tokio::time::interval(MEDIA_RECONCILE_INTERVAL);
        media_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::spawn(async move {
            loop {
                let media_due = tokio::select! {
                    () = stop.cancelled() => break,
                    _ = tick.tick() => false,
                    _ = media_tick.tick() => true,
                    changed = updates.changed() => { if changed.is_err() { break; } false },
                };
                let Some(manager) = weak.upgrade() else {
                    break;
                };
                if let Err(error) = manager.refresh().await {
                    tracing::warn!(%error, "call binding projection refresh failed; retrying on next scan");
                }
                for (tenant_id, authority) in manager.authorities().await {
                    if media_due {
                        if let Err(error) = authority
                            .reconcile_media_bindings(crate::time::now_ms())
                            .await
                        {
                            tracing::warn!(%tenant_id, %error, "bound media reconciliation failed; preserving unconfirmed bindings");
                        }
                    }
                    match authority.drain_due(crate::time::now_ms()).await {
                        Ok(summary) if summary.pending != 0 => {
                            tracing::warn!(%tenant_id, pending=summary.pending, "SFU drain work remains pending")
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(%tenant_id, %error, "SFU drain pass failed; retrying")
                        }
                    }
                }
            }
        });
    }
}
