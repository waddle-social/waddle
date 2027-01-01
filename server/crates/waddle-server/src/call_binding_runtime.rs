//! Production orchestration of tenant-local call binding authorities.
//!
//! The routing table is a proposal for new calls, never the authority for an
//! incumbent call. Each authority commits its selection/binding in the owning
//! tenant's own database. Retained endpoints are reconstructed from their
//! persisted nonsecret descriptors and credential files; failure to reconstruct
//! one reserves an unavailable route instead of choosing today's provider.

mod admission_notices;
mod waiting_room;

use std::collections::HashSet;
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use dashmap::DashMap;
use jid::{BareJid, DomainPart, FullJid};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use waddle_broker_core::identity::TenantId;
use waddle_sfu::{
    CallId, CallRoomOwner, CallsDenial, CallsQuotaDefaults, Identity, JtiHash, ObservedCallSids,
    RoomSid, SfuRouter, TenantCallsPolicy, TenantSfu, TrackSid, WebsocketUrl,
};
use waddle_xmpp::registry::OutboundStanza;
use waddle_xmpp::xep::xep0166;
use waddle_xmpp_core::Stanza;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::{Action, Jingle, Reason, SessionId};

use waddle_xmpp::xep::xep_waddle_call_notice::NoticeCode;

use crate::audit_trail::{
    AccountSubject, AuditActor, AuthorizedParticipant, CallParticipant, HostMuteTarget,
    ParticipantLeaveReason, ParticipantObservation, ParticipantSnapshot, ResolvedParticipant,
    RoomOccupant,
};
use crate::call_binding::{
    BindingEndReason, BindingId, CallBinding, CallBindingError, CallBindingStore, CallWaitingRoom,
    ProviderDescriptor, ProviderKind, ProviderState, WaitingRoomRaise,
};
use crate::call_binding_authority::{
    CallBindingAuthority, CallBindingAuthorityError, RecheckedProviderAction, TokenAdmissions,
};
use crate::call_notices::ActiveNotice;
use crate::call_teardown_outbox::{
    CallTeardownIntentId, CallTeardownOutboxStore, CallTeardownPersistenceSupervisor,
};
use crate::call_waiting_room::delivery::NoticeDelivery;
use crate::call_waiting_room::knock::{Answer, KnockRequest};
use crate::call_waiting_room::{
    AccountStanding, AdmissionGate, AdmissionRequest, WaitingRoomRefusal,
};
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
use waddle_xmpp::muc::WaitingRoomLevel;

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
    #[error("the room cannot say what standing the participant has")]
    StandingUnavailable,
    #[error("the authenticated participant belongs to no served account tenant")]
    UnknownParticipantTenant,
    #[error("call binding runtime has been shut down")]
    Stopped,
}

impl CallBindingManagerError {
    pub(crate) fn participant_removed(&self) -> bool {
        matches!(
            self,
            Self::Authority(CallBindingAuthorityError::Store(
                CallBindingError::ParticipantRemoved
            )) | Self::Store(CallBindingError::ParticipantRemoved)
        )
    }

    pub(crate) fn call_locked(&self) -> bool {
        matches!(
            self,
            Self::Authority(CallBindingAuthorityError::Store(
                CallBindingError::CallLocked
            )) | Self::Store(CallBindingError::CallLocked)
        )
    }

    pub(crate) fn waiting_room_refusal(&self) -> Option<WaitingRoomRefusal> {
        match self {
            Self::Authority(CallBindingAuthorityError::Store(CallBindingError::WaitingRoom(
                refusal,
            )))
            | Self::Store(CallBindingError::WaitingRoom(refusal)) => Some(*refusal),
            _ => None,
        }
    }

    /// The tenant's room limit, when it is why a new call was refused.
    pub(crate) fn room_limit(&self) -> Option<u32> {
        match self {
            Self::Authority(CallBindingAuthorityError::Store(CallBindingError::RoomLimit {
                limit,
            }))
            | Self::Store(CallBindingError::RoomLimit { limit }) => Some(*limit),
            _ => None,
        }
    }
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
        // This path also runs without a tenant manifest directory. Validate
        // the exact file we are about to activate in both deployment modes.
        let (root, specs) = read_retained_shared_specs(
            std::env::var_os(RETAINED_SHARED_FILE),
            &mut current_shared_signing_names(),
        )?;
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
                .position(|handle| handle.sfu.endpoint() == &config.ws_url);
            let previous = index.map(|index| &handles[index]);
            match resolver.build_retained_sfu(config, None, previous) {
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

    fn for_endpoint(&self, endpoint: &WebsocketUrl) -> Option<Arc<TenantSfu>> {
        self.handles
            .lock()
            .ok()?
            .iter()
            .find(|handle| handle.sfu.endpoint() == endpoint)
            .map(|handle| Arc::clone(&handle.sfu))
    }
}

/// Shared providers are deployment configuration, never a tenant choice.
/// Refuse duplicate signing names without including them in diagnostics.
pub(crate) fn shared_issuer_names() -> anyhow::Result<HashSet<String>> {
    let mut names = current_shared_signing_names();
    read_retained_shared_specs(std::env::var_os(RETAINED_SHARED_FILE), &mut names)?;
    Ok(names)
}

fn current_shared_signing_names() -> HashSet<String> {
    let mut names = HashSet::new();
    for var in ["LIVEKIT_API_KEY", "LIVEKIT_WEBHOOK_KEY"] {
        if let Ok(name) = std::env::var(var) {
            names.insert(name.trim().to_owned());
        }
    }
    names
}

fn read_retained_shared_specs(
    path: Option<OsString>,
    names: &mut HashSet<String>,
) -> anyhow::Result<(Option<PathBuf>, Vec<TenantSfuSpec>)> {
    let (root, specs) = match path {
        Some(path) => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                anyhow::bail!("{RETAINED_SHARED_FILE} must be an absolute path");
            }
            let root = path
                .parent()
                .ok_or_else(|| anyhow::anyhow!("{RETAINED_SHARED_FILE} has no parent directory"))?
                .to_path_buf();
            let contents = std::fs::read(&path)
                .map_err(|error| anyhow::anyhow!("cannot read {RETAINED_SHARED_FILE}: {error}"))?;
            // Do not echo candidate JSON or serde's input values into logs.
            let specs = serde_json::from_slice::<Vec<TenantSfuSpec>>(&contents).map_err(|_| {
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
        let api = spec.api_key.trim();
        let issuer = spec.webhook_api_key.as_deref().map_or(api, str::trim);
        if !names.insert(api.to_owned()) || (issuer != api && !names.insert(issuer.to_owned())) {
            anyhow::bail!(
                "duplicate signing key name across shared SFUs in {RETAINED_SHARED_FILE}"
            );
        }
    }
    Ok((root, specs))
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
    install_call_binding_manager_with_quota_defaults_for_test(
        state,
        router,
        shared,
        drain_max,
        CallsQuotaDefaults::default(),
    )
    .await
}

/// [`install_call_binding_manager_for_test`] for a deployment that sets a
/// default calls quota.
#[cfg(any(test, feature = "test-support"))]
pub async fn install_call_binding_manager_with_quota_defaults_for_test(
    state: &Arc<AppState>,
    router: Arc<SfuRouter>,
    shared: Option<(ProviderDescriptor, Arc<TenantSfu>)>,
    drain_max: Duration,
    quota_defaults: CallsQuotaDefaults,
) -> anyhow::Result<Arc<CallBindingManager>> {
    let manager = Arc::new(CallBindingManager::new(
        state,
        router,
        shared,
        RetainedSharedSfus::empty(),
        drain_max,
        quota_defaults,
    )?);
    state.install_call_binding_manager(Arc::clone(&manager))?;
    manager.refresh().await?;
    Ok(manager)
}

pub(crate) fn drain_max_from_env() -> anyhow::Result<Duration> {
    parse_drain_max(std::env::var(DRAIN_MAX_ENV))
}

fn parse_drain_max(value: Result<String, std::env::VarError>) -> anyhow::Result<Duration> {
    let seconds = match value {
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
    // Do not retain all unrelated service/actor handles merely to finish an
    // SFU drain; whole-tenant eviction cancels the entry.
    services: Weak<TenantServices>,
    outbox: Arc<CallTeardownOutboxStore>,
    persistence: CallTeardownPersistenceSupervisor,
    persistence_stop: tokio_util::sync::CancellationToken,
    deliveries: Arc<crate::server::routes::webhook_delivery::DatabaseWebhookDeliveryStore>,
    store: CallBindingStore,
    authority: Arc<CallBindingAuthority>,
    selection: Mutex<TenantSelection>,
    maintenance: TenantMaintenance,
    notice_maintenance: TenantMaintenance,
    notice_delivery: NoticeDelivery,
}

impl Drop for TenantBindingEntry {
    fn drop(&mut self) {
        self.persistence_stop.cancel();
    }
}

/// The pass belongs to one exact entry/authority, not to a tenant-ID
/// slot that a later storage generation can reuse. Detach cancels and
/// joins it before dropping the old database and projection.
#[derive(Default)]
struct TenantMaintenance {
    state: Mutex<MaintenanceState>,
}

#[derive(Default)]
struct MaintenanceState {
    pending_media: bool,
    pass: Option<tokio::task::JoinHandle<()>>,
}

impl TenantMaintenance {
    async fn schedule<F>(
        &self,
        media_due: bool,
        entry_stop: CancellationToken,
        server_stop: CancellationToken,
        run: impl FnOnce(bool) -> F,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut state = self.state.lock().await;
        if entry_stop.is_cancelled() || server_stop.is_cancelled() {
            return;
        }
        state.pending_media |= media_due;
        if let Some(pass) = state.pass.as_mut() {
            if !pass.is_finished() {
                return;
            }
            if let Err(error) = pass.await {
                tracing::warn!(%error, "tenant call maintenance task stopped");
            }
        }
        let pass = run(std::mem::take(&mut state.pending_media));
        state.pass = Some(tokio::spawn(async move {
            tokio::select! {
                biased;
                () = entry_stop.cancelled() => {},
                () = server_stop.cancelled() => {},
                () = pass => {},
            }
        }));
    }

    async fn join_cancelled(&self) {
        let mut state = self.state.lock().await;
        // Poll by reference: a cancelled detach cannot lose the handle
        // and let a later detach race the still-running provider future.
        if let Some(pass) = state.pass.as_mut() {
            if let Err(error) = pass.await {
                tracing::warn!(%error, "tenant call maintenance task stopped");
            }
            state.pass = None;
        }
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
            .position(|provider| provider.sfu.endpoint() == endpoint)
    }

    fn cache_dedicated(&mut self, provider: Arc<DedicatedSfu>) {
        if let Some(index) = self.dedicated_index(provider.sfu.endpoint()) {
            self.dedicated[index] = provider;
        } else {
            self.dedicated.push(provider);
        }
    }
}

#[derive(Default)]
struct RefreshReport {
    healthy: Vec<(ResolvedTenant, CancellationToken)>,
    first_error: Option<CallBindingManagerError>,
}

pub struct CallBindingManager {
    app_state: Weak<AppState>,
    router: Arc<SfuRouter>,
    current_shared: Option<(ProviderDescriptor, Arc<TenantSfu>)>,
    retained_shared: Arc<RetainedSharedSfus>,
    drain_max_ms: i64,
    quota_defaults: CallsQuotaDefaults,
    entries: DashMap<TenantId, Arc<TenantBindingEntry>>,
}

impl CallBindingManager {
    pub(crate) fn new(
        state: &Arc<AppState>,
        router: Arc<SfuRouter>,
        current_shared: Option<(ProviderDescriptor, Arc<TenantSfu>)>,
        retained_shared: RetainedSharedSfus,
        drain_max: Duration,
        quota_defaults: CallsQuotaDefaults,
    ) -> anyhow::Result<Self> {
        let drain_max_ms = i64::try_from(drain_max.as_millis())?;
        router.require_durable_binding();
        Ok(Self {
            app_state: Arc::downgrade(state),
            router,
            current_shared,
            retained_shared: Arc::new(retained_shared),
            drain_max_ms,
            quota_defaults,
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
    ) -> Result<(waddle_sfu::CallTenantScope, TenantCallsPolicy), CallBindingManagerError> {
        let state = self.state()?;
        let table = state.tenant_resolver.snapshot()?;
        let tenant = self
            .active_owner(&state, &table, call_id)
            .ok_or(CallBindingManagerError::UnknownOwner)?;
        let calls = self.calls_policy(&tenant);
        Ok((tenant.into_call_scope(), calls))
    }

    /// The calls policy enforced for `tenant`: its manifest's, with the
    /// deployment's default for each limit the manifest leaves out.
    pub(crate) fn calls_policy(&self, tenant: &ResolvedTenant) -> TenantCallsPolicy {
        tenant.calls.or_defaults(self.quota_defaults)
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
        // Acquire the per-tenant map entry first. Eviction publishes the
        // removed routing table before taking this same map lock. A caller
        // holding an older table cannot recreate an entry after detach.
        let slot = self.entries.entry(tenant.tenant_id.clone());
        let active = state.tenant_resolver.active_tenant(&tenant.tenant_id);
        if !active.is_some_and(|active| {
            active.xmpp_domain == tenant.xmpp_domain
                && active.muc_domain == tenant.muc_domain
                && active.identity_only == tenant.identity_only
        }) {
            return Err(CallBindingManagerError::UnknownOwner);
        }
        let runtime = state
            .tenant_runtime(&tenant.tenant_id)
            .ok_or(CallBindingManagerError::OwnerStorageUnavailable)?;
        let services = runtime
            .own_services()
            .ok_or(CallBindingManagerError::OwnerStorageUnavailable)?;
        let muc = (!tenant.identity_only).then(|| tenant.muc_domain.clone());
        let entry = slot.or_insert_with(|| {
            let persistence_stop = tokio_util::sync::CancellationToken::new();
            let persistence = CallTeardownPersistenceSupervisor::new_cancellable(
                Arc::clone(&services.call_teardown_outbox),
                tokio::runtime::Handle::current(),
                persistence_stop.clone(),
            );
            Arc::new(TenantBindingEntry {
                account_domain: tenant.xmpp_domain.clone(),
                muc_domain: muc.clone(),
                services: Arc::downgrade(services),
                outbox: Arc::clone(&services.call_teardown_outbox),
                persistence: persistence.clone(),
                persistence_stop,
                deliveries: Arc::clone(runtime.webhook_deliveries()),
                store: services.call_bindings.clone(),
                authority: Arc::new(
                    CallBindingAuthority::new(
                        services.db.global().clone(),
                        Arc::clone(&self.router),
                        tenant.xmpp_domain.clone(),
                        muc.clone(),
                    )
                    .with_revoked_token_sink(Arc::new(persistence)),
                ),
                selection: Mutex::new(TenantSelection::default()),
                maintenance: TenantMaintenance::default(),
                notice_maintenance: TenantMaintenance::default(),
                notice_delivery: NoticeDelivery::default(),
            })
        });
        if entry.persistence_stop.is_cancelled()
            || entry.account_domain != tenant.xmpp_domain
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
        if entry.persistence_stop.is_cancelled() {
            return Err(CallBindingAuthorityError::Detached.into());
        }
        if !Arc::ptr_eq(table, &resolver.snapshot()?) {
            return Err(CallBindingManagerError::ConfigurationChanged);
        }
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
                    resolver.build_retained_sfu(
                        configured.accepted_config().clone(),
                        configured.tenant_scope.clone(),
                        Some(retained),
                    )?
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
            if !resolver.activate_retained_sfu(table, &provider)? {
                return Err(CallBindingManagerError::ConfigurationChanged);
            }
            selection.cache_dedicated(provider);
        }
        Ok(())
    }

    async fn recover_entry(
        &self,
        resolver: &Arc<TenantHostResolver>,
        tenant_id: &TenantId,
        entry: &TenantBindingEntry,
    ) -> Result<(), CallBindingManagerError> {
        let mut selection = entry.selection.lock().await;
        if entry.persistence_stop.is_cancelled() {
            return Err(CallBindingAuthorityError::Detached.into());
        }
        let table = resolver.snapshot()?;
        // Accepting providers use only handles already authorized by the
        // routing table. Historical credentials are recovered from the
        // durable descriptor only for draining endpoints outside that table.
        let records = entry.store.providers().await?;
        selection.dedicated.retain(|handle| {
            records.iter().any(|record| {
                record.state != ProviderState::Retired
                    && record.descriptor.endpoint() == handle.sfu.endpoint()
            })
        });
        for record in records {
            if record.state == ProviderState::Retired
                || record.descriptor.kind() != ProviderKind::Dedicated
            {
                continue;
            }
            let index = selection.dedicated_index(record.descriptor.endpoint());
            let previous = index.map(|index| &selection.dedicated[index]);
            if let Some((spec, configured)) = table.configured_sfu(tenant_id) {
                let descriptor = ProviderDescriptor::dedicated(spec)?;
                if descriptor.endpoint() == record.descriptor.endpoint() {
                    if let Some(configured) = configured {
                        let handle = match previous {
                            Some(retained) if !Arc::ptr_eq(&retained.sfu, &configured.sfu) => {
                                resolver.build_retained_sfu(
                                    configured.accepted_config().clone(),
                                    configured.tenant_scope.clone(),
                                    Some(retained),
                                )?
                            }
                            _ => Arc::clone(configured),
                        };
                        if !resolver.activate_retained_sfu(&table, &handle)? {
                            return Err(CallBindingManagerError::ConfigurationChanged);
                        }
                        selection.cache_dedicated(handle);
                    }
                    // Even when the accepted manifest has no available
                    // handle, do not bypass its validation by reading files.
                    continue;
                }
            }
            if !matches!(record.state, ProviderState::Draining { .. }) {
                // A different replica may accept an endpoint before this
                // replica receives the replacement manifest. Preserve any
                // previously accepted handle or its unavailable reservation.
                continue;
            }
            let Some(spec) = record.descriptor.dedicated_spec().cloned() else {
                continue;
            };
            let load_resolver = Arc::clone(resolver);
            let load_tenant = tenant_id.clone();
            let previous = previous.cloned();
            let loaded = tokio::task::spawn_blocking(move || {
                load_resolver.load_retained_dedicated_sfu(&load_tenant, &spec, previous.as_ref())
            })
            .await
            .map_err(|error| {
                tracing::warn!(%tenant_id, %error, "retained dedicated SFU loader stopped");
                CallBindingManagerError::ProviderUnavailable
            })?;
            match loaded {
                Ok(handle) => {
                    if entry.store.provider(record.id).await?.as_ref() != Some(&record) {
                        // Another replica retired or reselected this provider
                        // while its historical credentials were being read.
                        continue;
                    }
                    if !resolver.activate_retained_sfu(&table, &handle)? {
                        return Err(CallBindingManagerError::ConfigurationChanged);
                    }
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
        self.refresh_report().await?.first_error.map_or(Ok(()), Err)
    }

    /// Failed tenants must not suppress healthy reconciliation, and a
    /// stale projection of a failed tenant must not be reconciled as if
    /// its durable bindings had been successfully refreshed.
    pub(crate) async fn refresh_reconciliation_scope(
        &self,
    ) -> Result<impl Fn(&CallId) -> bool + Send + Sync + 'static, CallBindingManagerError> {
        let healthy = self.refresh_report().await?.healthy;
        Ok(move |call: &CallId| {
            CallRoomOwner::parse(call.as_str()).is_some_and(|owner| {
                healthy
                    .iter()
                    .any(|(tenant, stop)| !stop.is_cancelled() && Self::matches(tenant, &owner))
            })
        })
    }

    async fn refresh_report(&self) -> Result<RefreshReport, CallBindingManagerError> {
        let state = self.state()?;
        let resolver = &state.tenant_resolver;
        if !self.retained_shared.specs.is_empty() {
            let retained = Arc::clone(&self.retained_shared);
            let resolver = Arc::clone(resolver);
            tokio::task::spawn_blocking(move || retained.refresh(&resolver))
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "retained shared SFU loader stopped");
                    CallBindingManagerError::ProviderUnavailable
                })?;
        }
        let table = resolver.snapshot()?;
        let tenants = table.served_tenants(&resolver.fallback_tenant());
        let mut report = RefreshReport::default();
        for tenant in &tenants {
            let result = async {
                let entry = self.entry(&state, tenant)?;
                self.sync_selection(resolver, &table, tenant, &entry)
                    .await?;
                self.recover_entry(resolver, &tenant.tenant_id, &entry)
                    .await?;
                Ok::<_, CallBindingManagerError>(entry.persistence_stop.clone())
            }
            .await;
            match result {
                Ok(stop) => report.healthy.push((tenant.clone(), stop)),
                Err(error) => {
                    tracing::warn!(tenant_id=%tenant.tenant_id, %error, "call binding recovery failed");
                    report.first_error.get_or_insert(error);
                }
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
        Ok(report)
    }

    /// Snapshot the authenticated account subjects before issuing any media
    /// credential. The participant's home and the database owner are
    /// independent, even when both accounts are served by this deployment.
    pub(crate) fn audit_subjects(
        &self,
        call_id: &CallId,
        identities: &[Identity],
        generation: Option<waddle_xmpp_core::OccupancySessionGeneration>,
        occupant_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
    ) -> Result<Vec<ResolvedParticipant>, CallBindingManagerError> {
        let state = self.state()?;
        let resolver = &state.tenant_resolver;
        let table = resolver.snapshot()?;
        let owner = self
            .active_owner(&state, &table, call_id)
            .ok_or(CallBindingManagerError::UnknownOwner)?;
        let room = match CallRoomOwner::parse(call_id.as_str()) {
            Some(CallRoomOwner::MucRoom(room)) => Some(room),
            Some(CallRoomOwner::Initiator(_)) => None,
            None => return Err(CallBindingManagerError::UnknownOwner),
        };
        let tenants = table.served_tenants(&resolver.fallback_tenant());
        identities
            .iter()
            .map(|identity| {
                let account = identity.as_jid().to_bare();
                let home = tenants
                    .iter()
                    .find(|tenant| tenant.xmpp_domain.as_str() == account.domain().as_str())
                    .ok_or(CallBindingManagerError::UnknownParticipantTenant)?;
                let room_occupant = room.as_ref().map(|room| RoomOccupant {
                    room: room.clone(),
                    occupant_id: waddle_xmpp::xep::xep0421::generate_occupant_id(
                        &account,
                        room,
                        occupant_secret,
                    ),
                });
                let account = AccountSubject {
                    account,
                    tenant: home.tenant_id.clone(),
                    room_occupant,
                };
                let subject = if home.tenant_id == owner.tenant_id {
                    CallParticipant::Member(account)
                } else {
                    CallParticipant::Visitor(account)
                };
                Ok(ResolvedParticipant {
                    identity: identity.clone(),
                    generation: room.as_ref().and(generation),
                    subject,
                })
            })
            .collect()
    }

    /// [`Self::audit_subjects`] for one device.
    pub(crate) fn audit_subject(
        &self,
        call_id: &CallId,
        device: &FullJid,
        occupant_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
    ) -> Result<CallParticipant, CallBindingManagerError> {
        let identity = Identity::from_jid(device.clone());
        self.audit_subjects(call_id, &[identity], None, occupant_secret)?
            .pop()
            .map(|resolved| resolved.subject)
            .ok_or(CallBindingManagerError::UnknownParticipantTenant)
    }

    fn audit_subject_is_current(
        resolver: &TenantHostResolver,
        owner: &TenantId,
        subject: &CallParticipant,
    ) -> bool {
        let (account, is_member) = match subject {
            CallParticipant::Member(account) => (account, true),
            CallParticipant::Visitor(account) => (account, false),
            // Guest credential issuance will supply its own grant authority.
            CallParticipant::Guest(_) => return false,
        };
        resolver
            .tenant_for_account_domain(account.account.domain().as_str())
            .is_some_and(|home| {
                home.xmpp_domain.as_str() == account.account.domain().as_str()
                    && home.tenant_id == account.tenant
                    && (home.tenant_id == *owner) == is_member
            })
    }

    /// Fixture setup uses an explicit service actor and still commits audit.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn admit(
        &self,
        call_id: &CallId,
        allow_new: bool,
    ) -> Result<CallBinding, CallBindingManagerError> {
        self.admit_for_participants(
            call_id,
            allow_new,
            AdmissionRequest::fixture(call_id, &[]),
            &AuditActor::Service(crate::audit_trail::AuditService::SignalingCleanup),
        )
        .await
    }

    pub(crate) async fn admit_for_participants(
        &self,
        call_id: &CallId,
        allow_new: bool,
        request: AdmissionRequest<'_>,
        starter: &AuditActor,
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
        if let AuditActor::Participant(subject) = starter {
            if !Self::audit_subject_is_current(resolver, &tenant.tenant_id, subject) {
                return Err(CallBindingManagerError::ConfigurationChanged);
            }
        }
        let room_limit = self.calls_policy(&tenant).max_concurrent_rooms;
        let admit = || async {
            let now = crate::time::now_ms();
            if allow_new {
                entry
                    .authority
                    .bind_authorized_with_actor(call_id, now, request, starter, room_limit)
                    .await
                    .map(Some)
            } else {
                entry
                    .authority
                    .admit_existing_for_participants(call_id, now, request)
                    .await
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
    #[cfg(any(test, feature = "test-support"))]
    pub async fn admit_exact(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
    ) -> Result<CallBinding, CallBindingManagerError> {
        self.admit_exact_for_participants(
            call_id,
            binding_id,
            AdmissionRequest::fixture(call_id, &[]),
        )
        .await
    }

    pub(crate) async fn admit_exact_for_participants(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
        request: AdmissionRequest<'_>,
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
            entry.authority.admit_exact_for_participants(
                call_id,
                binding_id,
                crate::time::now_ms(),
                request,
            )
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

    pub(crate) async fn publish_for_participants<T: Send + 'static>(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
        identities: &[Identity],
        subjects: &[AuthorizedParticipant],
        apply: impl FnOnce(
                Arc<dyn waddle_sfu::SfuService>,
                Result<(), CallsDenial>,
                Vec<ActiveNotice>,
            ) -> Option<T>
            + Send
            + 'static,
    ) -> Result<Option<T>, CallBindingManagerError> {
        self.publish_admission(
            call_id,
            binding_id,
            AdmissionRequest {
                identities,
                gate: AdmissionGate::Direct,
            },
            subjects,
            apply,
        )
        .await
    }

    /// Final authorized token publication must remain within the exact
    /// tenant database transaction, not only a process-local router lock.
    /// An end/rebind on another replica cannot overtake these events before
    /// they are committed and returned to signaling.
    pub(crate) async fn publish_admission<T: Send + 'static>(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
        request: AdmissionRequest<'_>,
        subjects: &[AuthorizedParticipant],
        apply: impl FnOnce(
                Arc<dyn waddle_sfu::SfuService>,
                Result<(), CallsDenial>,
                Vec<ActiveNotice>,
            ) -> Option<T>
            + Send
            + 'static,
    ) -> Result<Option<T>, CallBindingManagerError> {
        let state = self.state()?;
        let (tenant_id, entry) = self.entry_for_existing(&state, call_id)?;
        let (_, policy) = self.current_owner_policy(call_id)?;
        let participant_limit = policy.max_participants_per_room;
        if subjects.iter().any(|admission| {
            !Self::audit_subject_is_current(&state.tenant_resolver, &tenant_id, &admission.subject)
        }) {
            return Err(CallBindingManagerError::ConfigurationChanged);
        }
        Ok(entry
            .authority
            .publish_with_notices(
                call_id,
                binding_id,
                crate::time::now_ms(),
                request,
                TokenAdmissions {
                    subjects,
                    participant_limit,
                },
                {
                    let (router, call_id) = (Arc::clone(&self.router), call_id.clone());
                    move |admitted, notices| {
                        router
                            .with_binding_service(&call_id, binding_id, |sfu| {
                                apply(sfu, admitted, notices)
                            })
                            .flatten()
                    }
                },
            )
            .await?)
    }

    pub(crate) async fn update_active_notice(
        &self,
        call_id: &CallId,
        binding: BindingId,
        code: NoticeCode,
        notice: Option<ActiveNotice>,
    ) -> Result<(), CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        entry
            .authority
            .update_active_notice(call_id, binding, code, notice)
            .await?;
        Ok(())
    }

    fn entry_for_existing(
        &self,
        state: &AppState,
        call_id: &CallId,
    ) -> Result<(TenantId, Arc<TenantBindingEntry>), CallBindingManagerError> {
        let table = state.tenant_resolver.snapshot()?;
        let tenant = self
            .active_owner(state, &table, call_id)
            .ok_or(CallBindingManagerError::UnknownOwner)?;
        let entry = self.entry(state, &tenant)?;
        Ok((tenant.tenant_id, entry))
    }

    pub(crate) async fn call_locked(
        &self,
        binding: &CallBinding,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry.store.locked(binding.id).await?)
    }

    /// The waiting-room level in force for `binding`, for the gate that
    /// admits people to the call.
    pub async fn waiting_room(
        &self,
        binding: &CallBinding,
    ) -> Result<CallWaitingRoom, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry.authority.waiting_room(binding).await?)
    }

    pub(crate) async fn answer_knock(
        &self,
        call: CallId,
        request: KnockRequest,
    ) -> Result<Answer, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &call)?;
        Ok(entry.authority.answer_knock(call, request).await?)
    }

    pub(crate) async fn check_marker(
        &self,
        call: CallId,
        room: BareJid,
        device: Identity,
        standing: AccountStanding,
    ) -> Result<(), CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &call)?;
        Ok(entry
            .store
            .check_marker(call, room, entry.account_domain.clone(), device, standing)
            .await?)
    }

    pub(crate) async fn raise_waiting_room(
        &self,
        binding: &CallBinding,
        moderator: &Identity,
        occupant_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
        level: WaitingRoomLevel,
    ) -> Result<WaitingRoomRaise, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        let actor = self.host_actor(binding, moderator, occupant_secret)?;
        Ok(entry
            .authority
            .raise_waiting_room(binding, actor, level)
            .await?)
    }

    fn host_actor(
        &self,
        binding: &CallBinding,
        moderator: &Identity,
        occupant_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
    ) -> Result<AuditActor, CallBindingManagerError> {
        self.audit_subjects(
            &binding.call_id,
            std::slice::from_ref(moderator),
            None,
            occupant_secret,
        )?
        .pop()
        .map(|actor| AuditActor::Participant(actor.subject))
        .ok_or(CallBindingManagerError::UnknownParticipantTenant)
    }

    pub(crate) async fn record_host_lock(
        &self,
        binding: &CallBinding,
        moderator: &Identity,
        occupant_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
        locked: bool,
        present: Vec<Identity>,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        let actor = self.host_actor(binding, moderator, occupant_secret)?;
        Ok(entry
            .authority
            .record_host_lock(binding, actor, locked, present)
            .await?)
    }

    pub(crate) async fn admit_moderator(
        &self,
        call_id: &CallId,
        moderator: &Identity,
    ) -> Result<(), CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok(entry.authority.admit_moderator(call_id, moderator).await?)
    }

    pub(crate) async fn record_host_removal(
        &self,
        binding: &CallBinding,
        moderator: &Identity,
        occupant_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
        room_sid: waddle_sfu::RoomSid,
        targets: Vec<waddle_sfu::LiveParticipant>,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        let actor = self.host_actor(binding, moderator, occupant_secret)?;
        Ok(entry
            .authority
            .record_host_removal(binding, actor, room_sid, targets)
            .await?)
    }

    pub(crate) async fn record_host_mute_all<'a>(
        &self,
        binding: &CallBinding,
        moderator: &Identity,
        occupant_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
        targets: impl IntoIterator<Item = (&'a Identity, &'a [TrackSid])>,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        let targets: Vec<_> = targets.into_iter().collect();
        let identities: Vec<_> = std::iter::once(moderator)
            .chain(targets.iter().map(|(identity, _)| *identity))
            .cloned()
            .collect();
        let mut subjects = self
            .audit_subjects(&binding.call_id, &identities, None, occupant_secret)?
            .into_iter()
            .map(|participant| participant.subject);
        let moderator = subjects
            .next()
            .ok_or(CallBindingManagerError::UnknownParticipantTenant)?;
        let targets = targets
            .into_iter()
            .zip(subjects)
            .map(|((_, tracks), subject)| HostMuteTarget {
                subject,
                tracks: tracks.to_vec(),
            })
            .collect();
        Ok(entry
            .authority
            .record_host_mute_all(binding, AuditActor::Participant(moderator), targets)
            .await?)
    }

    pub(crate) async fn read_active_binding(
        &self,
        call_id: &CallId,
    ) -> Result<Option<CallBinding>, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok(entry.authority.read_active_binding(call_id).await?)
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
        intent_id: &CallTeardownIntentId,
    ) -> Result<waddle_sfu::TeardownExecution, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &intent.call_id)?;
        Ok(entry
            .authority
            .execute_teardown_for_intent(intent, intent_id)
            .await?)
    }

    pub(crate) async fn execute_removal(
        &self,
        intent: &waddle_sfu::CallTeardownIntentLite,
        intent_id: &CallTeardownIntentId,
    ) -> Result<waddle_sfu::TeardownExecution, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &intent.call_id)?;
        Ok(entry
            .authority
            .execute_removal_for_intent(intent, intent_id)
            .await?)
    }

    /// Recheck the host's current occupant authorization after claiming the
    /// identity-scoped durable provider reservation, before any admin RPC.
    pub(crate) async fn execute_teardown_rechecked(
        &self,
        intent: &waddle_sfu::CallTeardownIntentLite,
        intent_id: &CallTeardownIntentId,
        authorize: impl Future<Output = RecheckedProviderAction> + Send,
    ) -> Result<waddle_sfu::TeardownExecution, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &intent.call_id)?;
        Ok(entry
            .authority
            .execute_teardown_rechecked(intent, intent_id, authorize)
            .await?)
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

    pub(crate) async fn end_unpublished(
        &self,
        binding: &CallBinding,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry
            .authority
            .end_unpublished(binding, crate::time::now_ms())
            .await?)
    }

    pub(crate) async fn observe_participant_joined(
        &self,
        binding: &CallBinding,
        identity: &Identity,
        evidence: &ObservedCallSids,
        jti_hash: Option<&JtiHash>,
    ) -> Result<ParticipantObservation, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry
            .authority
            .observe_join_with_credential(
                &binding.call_id,
                binding.id,
                identity,
                evidence,
                jti_hash,
                crate::time::now_ms(),
            )
            .await?)
    }

    pub(crate) async fn eject_waiting_participant(
        &self,
        binding: &CallBinding,
        identity: &Identity,
        evidence: &ObservedCallSids,
        standing: AccountStanding,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry
            .authority
            .eject_waiting_participant(binding, identity, evidence, standing)
            .await?)
    }

    pub(crate) async fn observe_participant_left(
        &self,
        binding: &CallBinding,
        identity: &Identity,
        evidence: &ObservedCallSids,
        reason: ParticipantLeaveReason,
    ) -> Result<ParticipantObservation, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry
            .authority
            .observe_participant_left(
                &binding.call_id,
                binding.id,
                identity,
                evidence,
                crate::time::now_ms(),
                reason,
            )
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

    pub(crate) async fn departure_projection_current(
        &self,
        call_id: &CallId,
        id: BindingId,
        identity: &Identity,
        room_sid: &RoomSid,
        participant_sid: &waddle_sfu::ParticipantSid,
        signed_generation: Option<waddle_xmpp_core::OccupancySessionGeneration>,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok(entry
            .authority
            .departure_projection_current(
                call_id,
                id,
                identity,
                room_sid,
                participant_sid,
                signed_generation,
            )
            .await?)
    }

    pub(crate) async fn participant_snapshot_for_call(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
    ) -> Result<Option<ParticipantSnapshot>, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok(entry
            .authority
            .participant_snapshot_for_call(call_id, binding_id)
            .await?)
    }

    pub(crate) async fn end_observed_room(
        &self,
        call_id: &CallId,
        binding_id: BindingId,
        room_sid: &RoomSid,
        expected_last_admitted_at_ms: i64,
        snapshot: &ParticipantSnapshot,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok(entry
            .authority
            .end_observed_room_with_snapshot(
                call_id,
                binding_id,
                room_sid,
                expected_last_admitted_at_ms,
                crate::time::now_ms(),
                snapshot,
            )
            .await?)
    }

    /// Teardown producers use only the owning tenant's outbox.
    pub fn binding_outbox(&self, call_id: &CallId) -> Option<Arc<CallTeardownOutboxStore>> {
        let state = self.state().ok()?;
        let (_, entry) = self.entry_for_existing(&state, call_id).ok()?;
        Some(Arc::clone(&entry.outbox))
    }

    /// Capture one owning entry for the initial write and any retry. A
    /// manifest transition must not re-route a failed write to another store.
    pub(crate) fn binding_teardown_producer(
        &self,
        call_id: &CallId,
    ) -> Result<
        (
            Arc<CallTeardownOutboxStore>,
            CallTeardownPersistenceSupervisor,
        ),
        CallBindingManagerError,
    > {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        Ok((Arc::clone(&entry.outbox), entry.persistence.clone()))
    }

    pub(crate) fn binding_persistence(
        &self,
        call_id: &CallId,
    ) -> Result<CallTeardownPersistenceSupervisor, CallBindingManagerError> {
        let state = self.state()?;
        let resolver = &state.tenant_resolver;
        let table = resolver.snapshot()?;
        let owner = self.active_owner(&state, &table, call_id);
        if !Arc::ptr_eq(&table, &resolver.snapshot()?) {
            return Err(CallBindingManagerError::ConfigurationChanged);
        }
        let tenant = owner.ok_or(CallBindingManagerError::UnknownOwner)?;
        // The owner existed at the routing snapshot. If it changes while we
        // look up storage, retry against the new snapshot rather than
        // treating a racing rebuild/eviction as permanent loss of ownership.
        let entry = self.entry(&state, &tenant).map_err(|error| match error {
            CallBindingManagerError::UnknownOwner => CallBindingManagerError::ConfigurationChanged,
            other => other,
        })?;
        Ok(entry.persistence.clone())
    }

    /// Informational ingress and egress events never acquire a live route.
    /// An earlier binding to this exact provider is enough to attribute them.
    pub(crate) async fn accepts_service_webhook(
        &self,
        call_id: &CallId,
        signer: &waddle_sfu::WebhookSigner,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, call_id)?;
        let kind = if signer.scope.is_some() {
            ProviderKind::Dedicated
        } else {
            ProviderKind::Shared
        };
        Ok(entry
            .store
            .carried_call(call_id, &signer.endpoint, kind)
            .await?)
    }

    pub(crate) fn binding_webhook_deliveries(
        &self,
        call_id: &CallId,
    ) -> Option<(
        TenantId,
        Arc<crate::server::routes::webhook_delivery::DatabaseWebhookDeliveryStore>,
    )> {
        let state = self.state().ok()?;
        let (tenant_id, entry) = self.entry_for_existing(&state, call_id).ok()?;
        Some((tenant_id, Arc::clone(&entry.deliveries)))
    }

    /// Reporters may submit credential revocations while finishing local
    /// cleanup. Preserve the tenant writers through those final commits.
    pub(crate) async fn drain_teardown_writers(&self) {
        let writers: Vec<_> = self
            .entries
            .iter()
            .map(|entry| entry.persistence.clone())
            .collect();
        futures::future::join_all(writers.iter().map(CallTeardownPersistenceSupervisor::drain))
            .await;
    }

    pub async fn authorities(&self) -> Vec<(TenantId, Arc<CallBindingAuthority>)> {
        self.entries
            .iter()
            .filter(|entry| !entry.persistence_stop.is_cancelled())
            .map(|entry| (entry.key().clone(), Arc::clone(&entry.authority)))
            .collect()
    }

    /// Whole-tenant storage eviction closes this runtime projection. The
    /// authority fence joins any local in-flight publication and removes its
    /// exact cached routes before the storage owner is released. Existing
    /// durable rows remain available on an ordinary eviction; only the
    /// separate, explicit tenant purge may remove them.
    pub(crate) async fn detach_tenant(&self, tenant_id: &TenantId) {
        let entry = {
            let Some(entry) = self.entries.get(tenant_id) else {
                return;
            };
            if self
                .state()
                .is_ok_and(|state| state.tenant_resolver.active_tenant(tenant_id).is_some())
            {
                return;
            }
            entry.persistence_stop.cancel();
            // Leave the cancelled entry in the map until detach releases all
            // routes. Even a newly published tenant must wait rather than
            // installing a projection the old authority can still remove.
            Arc::clone(entry.value())
        };
        // A cancelled provider future may leave an uncertain operation
        // reservation; durable recovery will settle it. Do not allow the
        // retiring pass to hold database clones across storage removal.
        entry.notice_maintenance.join_cancelled().await;
        entry.maintenance.join_cancelled().await;
        let _selection = entry.selection.lock().await;
        entry.authority.detach().await;
        self.entries
            .remove_if(tenant_id, |_, current| Arc::ptr_eq(current, &entry));
    }

    /// Initial refresh must have completed before spawning this loop. A
    /// tenant has at most one maintenance pass in flight; a stalled media
    /// provider cannot stall refresh or a different tenant's drain.
    pub(crate) fn spawn(
        manager: &Arc<Self>,
        stop: tokio_util::sync::CancellationToken,
        confirmed_destroyed: Arc<HashSet<BindingId>>,
    ) {
        Self::spawn_admission_notices(manager, stop.clone());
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
                let entries: Vec<_> = manager
                    .entries
                    .iter()
                    .map(|entry| (entry.key().clone(), Arc::clone(entry.value())))
                    .collect();
                for (tenant_id, entry) in entries {
                    let confirmed_destroyed = Arc::clone(&confirmed_destroyed);
                    let weak = weak.clone();
                    let authority = Arc::clone(&entry.authority);
                    entry.maintenance.schedule(
                        media_due,
                        entry.persistence_stop.clone(),
                        stop.clone(),
                        move |media_due| async move {
                            match authority.drain_due_with_confirmed_absent(crate::time::now_ms(), &confirmed_destroyed).await {
                                Ok(summary) => {
                                    if summary.pending != 0 {
                                        tracing::warn!(%tenant_id, pending=summary.pending, "forced call ends remain pending");
                                    }
                                    if let Some(manager) = weak.upgrade() {
                                        manager.notify_direct_forced_ends(&authority, &summary).await;
                                    }
                                }
                                Err(CallBindingAuthorityError::Detached) => return,
                                Err(error) => {
                                    tracing::warn!(%tenant_id, %error, "forced call end pass failed; retrying");
                                }
                            }
                            if media_due {
                                if let Err(error) = authority.reconcile_media_bindings(crate::time::now_ms()).await {
                                    tracing::warn!(%tenant_id, %error, "bound media reconciliation failed; preserving unconfirmed bindings");
                                }
                            }
                        },
                    ).await;
                }
            }
        });
    }

    async fn notify_direct_forced_ends(
        &self,
        authority: &CallBindingAuthority,
        summary: &crate::call_binding_authority::DrainPassSummary,
    ) {
        let Ok(state) = self.state() else {
            return;
        };
        let Some(websocket_state) = state.bound_websocket_state() else {
            return;
        };
        let registry = &websocket_state.deps.protocol.connection_registry;
        for binding in &summary.ended_bindings {
            let Some(recipients) = summary.direct_end_recipients.get(&binding.id) else {
                continue;
            };
            let Some(end) = binding.end else {
                continue;
            };
            let Some(CallRoomOwner::Initiator(initiator)) =
                CallRoomOwner::parse(binding.call_id.as_str())
            else {
                continue;
            };
            let Some((_, sid)) = binding.call_id.as_str().split_once("::") else {
                continue;
            };
            let sid = SessionId(sid.to_owned());
            let admin_end = end.reason.admin_end();
            if let (Some(notice), Some(devices)) = (admin_end, &recipients.admin_notice) {
                let devices: Vec<_> = devices.iter().map(Identity::as_jid).collect();
                if let Err(error) = crate::call_notices::CallNotices::new(&websocket_state)
                    .send_admin_ended_direct(notice, &initiator, &sid, &devices)
                    .await
                {
                    tracing::warn!(binding_id = %binding.id, %error, "could not deliver direct admin-ended call notice");
                }
            }
            // A direct Jingle session needs an unambiguous pair. Never invent
            // an identity for an absent peer or notify a different resource.
            let [first, second] = recipients.signaling.as_slice() else {
                continue;
            };
            // The notice runs on the tenant's writer thread: it owns its
            // inputs and only enqueues with `try_send`.
            let (first, second) = (first.as_jid().clone(), second.as_jid().clone());
            let registry = Arc::clone(registry);
            // XEP-0166: an administrative end is ordinary state management,
            // not a call exceeding its allotted time.
            let detail = admin_end.map_or(end.reason.as_str(), |notice| notice.explanation());
            let publish = move || {
                for (from, to) in [(&first, &second), (&second, &first)] {
                    let mut reason = xep0166::reason_element(if admin_end.is_some() {
                        Reason::Success
                    } else {
                        Reason::Expired
                    });
                    reason.texts.insert("en".into(), detail.into());
                    let jingle =
                        Jingle::new(Action::SessionTerminate, sid.clone()).set_reason(reason);
                    let iq = Iq::Set {
                        from: Some(from.clone().into()),
                        to: Some(to.clone().into()),
                        id: format!("forced-call-end-{}", uuid::Uuid::new_v4()),
                        payload: jingle.into(),
                    };
                    let _ = registry.try_send_outbound_to_locally_hosted(
                        to,
                        OutboundStanza::new(Stanza::Iq(Box::new(iq))),
                    );
                }
            };
            if let Err(error) = authority
                .with_terminal_direct_notice(binding, publish)
                .await
            {
                tracing::warn!(binding_id = %binding.id, reason = detail, %error, "could not deliver forced-end Jingle termination");
            }
        }
    }
}

/// Deployment-only attestation for exact immutable bindings on permanently
/// destroyed providers. Never infer destruction from connection failures.
pub(crate) fn confirmed_destroyed_bindings_from_env() -> anyhow::Result<HashSet<BindingId>> {
    parse_confirmed_destroyed_bindings(std::env::var_os("WADDLE_CONFIRMED_DESTROYED_CALL_BINDINGS"))
}

fn parse_confirmed_destroyed_bindings(
    value: Option<OsString>,
) -> anyhow::Result<HashSet<BindingId>> {
    const ENV: &str = "WADDLE_CONFIRMED_DESTROYED_CALL_BINDINGS";
    let Some(value) = value else {
        return Ok(HashSet::new());
    };
    let value = value
        .into_string()
        .map_err(|_| anyhow::anyhow!("{ENV} must contain comma-separated binding UUIDs"))?;
    if value.trim().is_empty() {
        return Ok(HashSet::new());
    }
    value
        .split(',')
        .map(|id| {
            uuid::Uuid::parse_str(id.trim())
                .map(BindingId::from_uuid)
                .map_err(|_| anyhow::anyhow!("{ENV} must contain comma-separated binding UUIDs"))
        })
        .collect()
}

// Test the exact startup parsing paths without changing global environment
// variables in the parallel server unit-test process.
#[cfg(test)]
mod startup_config_tests {
    use super::*;

    #[test]
    fn drain_max_accepts_default_zero_and_explicit_seconds_but_rejects_invalid_ranges() {
        assert_eq!(
            parse_drain_max(Err(std::env::VarError::NotPresent)).expect("default"),
            Duration::from_secs(3600)
        );
        for seconds in [0, 17, 7200, i64::MAX as u64 / 1000] {
            assert_eq!(
                parse_drain_max(Ok(seconds.to_string())).expect("valid duration"),
                Duration::from_secs(seconds)
            );
        }
        for invalid in ["", "-1", "1.5", "forever", "18446744073709551615"] {
            assert!(parse_drain_max(Ok(invalid.into())).is_err());
        }
        assert!(parse_drain_max(Err(std::env::VarError::NotUnicode(OsString::new()))).is_err());
    }

    fn retained_spec(endpoint: &str) -> serde_json::Value {
        serde_json::json!({
            "wsUrl": endpoint,
            "apiKey": "retained-api-key",
            "apiSecretFile": "retained-api-secret",
            "turnHost": "turn.example.test",
            "turnSharedSecretFile": "retained-turn-secret"
        })
    }

    #[test]
    fn shared_config_rejects_a_retained_signer_collision_without_tenant_manifests() {
        let directory = tempfile::tempdir().expect("retained config directory");
        let file = directory.path().join("retained.json");
        let mut old = retained_spec("wss://old.example.test");
        old["webhookApiKey"] = serde_json::json!("separate-hook");
        let write = |specs: &[serde_json::Value]| {
            std::fs::write(&file, serde_json::to_vec(specs).expect("JSON")).expect("write");
        };
        write(std::slice::from_ref(&old));
        let read = |mut names: HashSet<String>| {
            read_retained_shared_specs(Some(file.clone().into_os_string()), &mut names)
        };
        for name in ["retained-api-key", "separate-hook"] {
            let error = read(HashSet::from([name.to_owned()])).expect_err("current signer in use");
            assert!(error.to_string().contains("duplicate signing key name"));
            assert!(!error.to_string().contains(name));
        }
        let mut other = retained_spec("wss://other.example.test");
        other["apiKey"] = serde_json::json!("separate-hook");
        write(&[old, other]);
        assert!(
            read(HashSet::new()).is_err(),
            "two retained signers collide"
        );
    }

    #[test]
    fn retained_shared_configuration_requires_absolute_readable_file_and_distinct_tls_endpoints() {
        let (root, specs) = read_retained_shared_specs(None, &mut HashSet::new())
            .expect("no retained configuration");
        assert!(root.is_none());
        assert!(specs.is_empty());
        assert!(
            read_retained_shared_specs(Some("relative.json".into()), &mut HashSet::new()).is_err()
        );

        let directory = tempfile::tempdir().expect("retained config directory");
        let file = directory.path().join("retained.json");
        let read =
            || read_retained_shared_specs(Some(file.clone().into_os_string()), &mut HashSet::new());
        assert!(
            read().is_err(),
            "an explicitly configured absent file is not empty configuration"
        );
        let write = |value: serde_json::Value| {
            std::fs::write(&file, serde_json::to_vec(&value).expect("JSON"))
                .expect("retained file");
        };
        let mut second = retained_spec("wss://second.example.test");
        second["apiKey"] = serde_json::json!("second-api-key");
        write(serde_json::json!([
            retained_spec("wss://old.example.test"),
            second
        ]));
        let (root, specs) = read().expect("valid retained configuration");
        assert_eq!(root.as_deref(), Some(directory.path()));
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].api_secret_file, "retained-api-secret");
        assert_eq!(specs[1].ws_url, "wss://second.example.test");

        write(serde_json::json!([
            retained_spec("wss://old.example.test"),
            retained_spec("wss://old.example.test/")
        ]));
        assert!(read().is_err(), "canonical aliases are duplicate providers");
        write(serde_json::json!([retained_spec("ws://old.example.test")]));
        assert!(read().is_err(), "retained providers require TLS");
        std::fs::write(&file, "invalid JSON").expect("invalid file");
        assert!(read().is_err());
    }

    #[test]
    fn destroyed_binding_attestation_requires_exact_uuids() {
        for absent in [None, Some("".into()), Some("   ".into())] {
            assert!(parse_confirmed_destroyed_bindings(absent)
                .expect("empty attestation")
                .is_empty());
        }
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        assert_eq!(
            parse_confirmed_destroyed_bindings(Some(
                format!(" {first}, {second}, {first} ").into()
            ))
            .expect("exact binding IDs"),
            HashSet::from([BindingId::from_uuid(first), BindingId::from_uuid(second)])
        );
        for invalid in [
            "*".to_owned(),
            format!("{first},"),
            format!("{first}, invalid"),
        ] {
            assert!(parse_confirmed_destroyed_bindings(Some(invalid.into())).is_err());
        }
    }
}

#[cfg(test)]
mod maintenance_tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_entry_joins_its_pass_before_replacement_maintenance() {
        let stop = CancellationToken::new();
        let server_stop = CancellationToken::new();
        let maintenance = TenantMaintenance::default();
        let database_owner = Arc::new(());
        let retained = Arc::clone(&database_owner);
        let (started, running) = tokio::sync::oneshot::channel();
        maintenance
            .schedule(false, stop.clone(), server_stop.clone(), |_| async move {
                let _owner = retained;
                started.send(()).expect("pass started");
                std::future::pending::<()>().await;
            })
            .await;
        tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .expect("scheduled pass")
            .expect("pass started");
        assert_eq!(Arc::strong_count(&database_owner), 2);
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), maintenance.join_cancelled())
            .await
            .expect("old pass was joined");
        assert_eq!(
            Arc::strong_count(&database_owner),
            1,
            "the old pass may not retain its database across tenant eviction"
        );
        maintenance
            .schedule(true, stop, server_stop.clone(), |_| async {
                panic!("cancelled entry cannot schedule work again");
            })
            .await;

        // A re-created entry has its own independent scheduling slot.
        let replacement = TenantMaintenance::default();
        let replacement_stop = CancellationToken::new();
        let (started, running) = tokio::sync::oneshot::channel();
        replacement
            .schedule(
                true,
                replacement_stop.clone(),
                server_stop,
                |media_due| async move {
                    started.send(media_due).expect("replacement started");
                },
            )
            .await;
        assert!(tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .expect("replacement scheduled")
            .expect("replacement started"));
        replacement_stop.cancel();
        replacement.join_cancelled().await;
    }
}
