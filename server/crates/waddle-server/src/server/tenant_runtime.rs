//! The tenant-scoped services of one tenant, injected at construction
//! (ADR-0022 "Design" item 1, PR 1 stage 1).
//!
//! [`AppState`] is per deployment: one database pool, one room registry, one
//! set of stores. ADR-0022 moves every durable table into the owning
//! tenant's database, so each tenant needs its own handle to storage. A
//! [`TenantRuntime`] names that tenant-scoped subset; [`TenantRuntimes`] holds
//! one per served tenant, the way
//! [`TenantExtensions`](crate::server::tenant_extensions::TenantExtensions)
//! holds one extension runtime per tenant: a copy-on-write map that readers
//! snapshot without holding a lock across an await, and that a routing-table
//! reload reconciles.
//!
//! # No behaviour change yet
//!
//! Every runtime today shares the deployment's objects: `db` is the one
//! shared [`DatabasePool`], and the stores, room registry and permission actor
//! are clones of the deployment's. Only `spaces_jid` and `muc_domain` differ
//! per tenant, because they already do in the routing table. Later PRs replace
//! these fields tenant by tenant (a per-tenant database handle in `db`, then
//! per-tenant stores and actors) without changing how consumers reach them: a
//! consumer asks [`AppState::tenant_runtime`] for the tenant it acts for and
//! reads the field it needs. The tenant comes from the authenticated session,
//! the managed room or the admin scope, never from request data, and the
//! lookup is one hash probe with no domain scan.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use jid::{BareJid, DomainPart};
use kameo::actor::ActorRef;
use tracing::info;
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::inbox::storage::InboxStorage;
use waddle_xmpp::muc::room_registry_actor::RoomRegistryActor;
use waddle_xmpp::pubsub::PubSubStorage;

use crate::channel_space_links::ChannelSpaceLinkStore;
use crate::db::lineage::LineageUuid;
use crate::db::DatabasePool;
use crate::permissions::PermissionActor;
use crate::server::routes::webhook_delivery::DatabaseWebhookDeliveryStore;
use crate::server::state::AppState;
use crate::server::tenant_scope::TenantScope;
use crate::server::tenant_services::TenantServices;
use crate::spaces_metadata::SpacesMetadataStore;
use crate::threads::storage::ThreadsStorage;
use waddle_xmpp::mam::MamStorage;
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::push::PushSubscriptionStore;
use waddle_xmpp::xep::xep0191::BlockingStorage;

/// The tenant id of [`TenantRuntimes::closed`]: in `.invalid` (RFC 2606),
/// so no manifest can name it.
const CLOSED_TENANT_ID: &str = "closed.invalid";

/// One tenant's storage handles, room registry and service addresses.
pub struct TenantRuntime {
    tenant_id: TenantId,
    /// The tenant's database: its own pool when built with
    /// [`TenantServices`], else the deployment's shared pool.
    pub db: Arc<DatabasePool>,
    /// The tenant's inbox projection storage.
    pub inbox_storage: Arc<dyn InboxStorage>,
    /// The tenant's PubSub/PEP storage.
    pub pubsub_storage: Arc<dyn PubSubStorage>,
    /// The tenant's Spaces metadata storage.
    pub spaces_metadata_store: Arc<dyn SpacesMetadataStore>,
    /// The tenant's channel to Space link storage.
    pub channel_space_link_store: Arc<dyn ChannelSpaceLinkStore>,
    /// The tenant's MUC room registry.
    pub room_registry: ActorRef<RoomRegistryActor>,
    /// The tenant's Spaces (XEP-0503) service address.
    pub spaces_jid: BareJid,
    /// The tenant's MUC (XEP-0045) service domain.
    pub muc_domain: DomainPart,
    /// The tenant's permission actor handle.
    pub permission_actor: ActorRef<PermissionActor>,
    /// The tenant's LiveKit webhook delivery ledger, on its database.
    webhook_deliveries: Arc<DatabaseWebhookDeliveryStore>,
    /// The tenant's own services; `None` while it shares the deployment's.
    services: Option<Arc<TenantServices>>,
    /// The deployment's ingress-side stores, bound at startup; read when the
    /// tenant has no services of its own.
    shared_ingress: Arc<SharedIngressCell>,
}

impl TenantRuntime {
    /// The tenant this runtime serves.
    pub fn tenant_id(&self) -> &TenantId {
        &self.tenant_id
    }

    /// The lineage of the tenant's own database. `None` while it is not
    /// verified, and for a tenant that shares the deployment's database: the
    /// deployment's lineage is never another tenant's.
    pub fn lineage(&self) -> Option<LineageUuid> {
        self.services.as_ref()?.lineage()
    }

    /// The tenant's XEP-0313 archive. `None` only before startup has bound
    /// the deployment's ingress stores.
    pub fn mam_storage(&self) -> Option<Arc<dyn MamStorage>> {
        match &self.services {
            Some(own) => Some(Arc::clone(&own.mam_storage) as Arc<dyn MamStorage>),
            None => self
                .shared_ingress
                .get()
                .map(|s| Arc::clone(&s.mam_storage)),
        }
    }

    /// The tenant's XEP-0160 pending-delivery storage.
    pub fn pending_delivery_storage(&self) -> Option<Arc<dyn PendingDeliveryStorage>> {
        match &self.services {
            Some(own) => {
                Some(Arc::clone(&own.pending_delivery_storage) as Arc<dyn PendingDeliveryStorage>)
            }
            None => self
                .shared_ingress
                .get()
                .map(|s| Arc::clone(&s.pending_delivery_storage)),
        }
    }

    /// The tenant's threads storage.
    pub fn threads_storage(&self) -> Option<Arc<dyn ThreadsStorage>> {
        match &self.services {
            Some(own) => Some(Arc::clone(&own.threads_storage) as Arc<dyn ThreadsStorage>),
            None => self
                .shared_ingress
                .get()
                .map(|s| Arc::clone(&s.threads_storage)),
        }
    }

    /// The tenant's XEP-0357 registration store.
    pub fn push_store(&self) -> Option<Arc<dyn PushSubscriptionStore>> {
        match &self.services {
            Some(own) => {
                Some(Arc::clone(&own.push_registration_store) as Arc<dyn PushSubscriptionStore>)
            }
            None => self.shared_ingress.get().map(|s| Arc::clone(&s.push_store)),
        }
    }

    /// The tenant's XEP-0191 blocking storage.
    /// A tenant on the deployment's shared objects answers with the
    /// blocking storage startup bound, else its database's.
    pub fn blocking_storage(&self) -> Arc<dyn BlockingStorage> {
        match (&self.services, self.shared_ingress.get()) {
            (None, Some(shared)) => Arc::clone(&shared.blocking_storage),
            _ => Arc::new(self.db.blocking_storage().clone()),
        }
    }

    /// The tenant's LiveKit webhook delivery ledger. Rows are keyed by tenant,
    /// so a tenant still on the deployment's shared database has its own.
    pub(crate) fn webhook_deliveries(&self) -> &Arc<DatabaseWebhookDeliveryStore> {
        &self.webhook_deliveries
    }

    /// The tenant's own database-backed services, `None` while it shares the
    /// deployment's.
    pub(crate) fn own_services(&self) -> Option<&Arc<TenantServices>> {
        self.services.as_ref()
    }

    /// True when this tenant has its own database-backed services rather than
    /// the deployment's shared ones.
    pub fn has_own_services(&self) -> bool {
        self.services.is_some()
    }
}

impl std::fmt::Debug for TenantRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantRuntime")
            .field("tenant_id", &self.tenant_id)
            .field("spaces_jid", &self.spaces_jid)
            .field("muc_domain", &self.muc_domain)
            .finish_non_exhaustive()
    }
}

/// The ingress-side stores the deployment builds at startup, after
/// [`AppState`], and the tenants that have no [`TenantServices`] of their own
/// share. Bound once through [`TenantRuntimes::bind_shared_ingress`].
#[derive(Clone)]
pub(crate) struct SharedIngressStores {
    pub(crate) mam_storage: Arc<dyn MamStorage>,
    pub(crate) pending_delivery_storage: Arc<dyn PendingDeliveryStorage>,
    pub(crate) blocking_storage: Arc<dyn BlockingStorage>,
    pub(crate) threads_storage: Arc<dyn ThreadsStorage>,
    pub(crate) push_store: Arc<dyn PushSubscriptionStore>,
}

/// The deployment's ingress-side stores, bound once at startup.
#[derive(Default)]
pub(crate) struct SharedIngressCell(RwLock<Option<Arc<SharedIngressStores>>>);

impl SharedIngressCell {
    fn get(&self) -> Option<Arc<SharedIngressStores>> {
        self.0.read().ok().and_then(|guard| guard.clone())
    }

    /// Bind the stores unless already bound; the first stay.
    fn bind(&self, stores: SharedIngressStores) -> bool {
        match self.0.write() {
            Ok(mut guard) if guard.is_none() => {
                *guard = Some(Arc::new(stores));
                true
            }
            _ => false,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn replace(&self, stores: SharedIngressStores) {
        if let Ok(mut guard) = self.0.write() {
            *guard = Some(Arc::new(stores));
        }
    }
}

/// The deployment's objects every runtime is cloned from, until a later PR
/// gives each tenant its own.
#[derive(Clone)]
pub(crate) struct SharedTenantServices {
    pub(crate) db: Arc<DatabasePool>,
    pub(crate) inbox_storage: Arc<dyn InboxStorage>,
    pub(crate) pubsub_storage: Arc<dyn PubSubStorage>,
    pub(crate) spaces_metadata_store: Arc<dyn SpacesMetadataStore>,
    pub(crate) channel_space_link_store: Arc<dyn ChannelSpaceLinkStore>,
    pub(crate) room_registry: ActorRef<RoomRegistryActor>,
    pub(crate) permission_actor: ActorRef<PermissionActor>,
}

/// What differs between tenants today: the service addresses of one served
/// tenant.
#[derive(Debug, Clone)]
pub(crate) struct TenantRuntimeInput {
    pub(crate) tenant_id: TenantId,
    pub(crate) spaces_jid: BareJid,
    pub(crate) muc_domain: DomainPart,
    /// The tenant's own database-backed services, or `None` to share the
    /// deployment's (the default tenant, until the storage switch).
    pub(crate) services: Option<Arc<TenantServices>>,
}

impl PartialEq for TenantRuntimeInput {
    fn eq(&self, other: &Self) -> bool {
        self.tenant_id == other.tenant_id
            && self.spaces_jid == other.spaces_jid
            && self.muc_domain == other.muc_domain
            && same_services(self.services.as_ref(), other.services.as_ref())
    }
}

fn same_services(a: Option<&Arc<TenantServices>>, b: Option<&Arc<TenantServices>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

/// The tenants a [`TenantRuntimes::reconcile`] pass added, rebuilt or removed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TenantRuntimeChanges {
    /// Tenants that had no runtime and now have one.
    pub added: Vec<TenantId>,
    /// Tenants whose runtime was rebuilt because their service addresses changed.
    pub rebuilt: Vec<TenantId>,
    /// Tenants that no longer have a runtime.
    pub removed: Vec<TenantId>,
}

type RuntimeMap = HashMap<TenantId, Arc<TenantRuntime>>;

/// Every served tenant's runtime, keyed by tenant. Copy-on-write: a reader
/// clones the current map's `Arc` and a reconcile swaps in a new one.
pub struct TenantRuntimes {
    shared: SharedTenantServices,
    shared_ingress: Arc<SharedIngressCell>,
    default_tenant: TenantId,
    runtimes: RwLock<Arc<RuntimeMap>>,
}

impl std::fmt::Debug for TenantRuntimes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantRuntimes")
            .field("default_tenant", &self.default_tenant)
            .field("runtimes", &self.snapshot())
            .finish_non_exhaustive()
    }
}

impl TenantRuntimes {
    /// A registry cloning each runtime from `shared`, serving `inputs` now.
    /// `default_tenant` names the runtime [`Self::default`] returns and
    /// should be one of `inputs`.
    pub(crate) fn new(
        shared: SharedTenantServices,
        default_tenant: TenantId,
        inputs: &[TenantRuntimeInput],
    ) -> Self {
        let runtimes = Self {
            shared,
            shared_ingress: Arc::new(SharedIngressCell::default()),
            default_tenant,
            runtimes: RwLock::new(Arc::new(HashMap::new())),
        };
        runtimes.reconcile(inputs);
        runtimes
    }

    fn snapshot(&self) -> Arc<RuntimeMap> {
        self.runtimes
            .read()
            .map_or_else(|_| Arc::new(HashMap::new()), |guard| Arc::clone(&guard))
    }

    fn build(&self, input: &TenantRuntimeInput) -> Arc<TenantRuntime> {
        let shared = &self.shared;
        let own = input.services.as_deref();
        let db = own.map_or_else(|| Arc::clone(&shared.db), |s| Arc::clone(&s.db));
        Arc::new(TenantRuntime {
            tenant_id: input.tenant_id.clone(),
            webhook_deliveries: Arc::new(DatabaseWebhookDeliveryStore::new(
                db.global().clone(),
                input.tenant_id.clone(),
            )),
            db,
            inbox_storage: own.map_or_else(
                || Arc::clone(&shared.inbox_storage),
                |s| Arc::clone(&s.inbox_storage) as Arc<dyn InboxStorage>,
            ),
            pubsub_storage: own.map_or_else(
                || Arc::clone(&shared.pubsub_storage),
                |s| Arc::clone(&s.pubsub_storage) as Arc<dyn PubSubStorage>,
            ),
            spaces_metadata_store: own.map_or_else(
                || Arc::clone(&shared.spaces_metadata_store),
                |s| Arc::clone(&s.spaces_metadata_store) as Arc<dyn SpacesMetadataStore>,
            ),
            channel_space_link_store: own.map_or_else(
                || Arc::clone(&shared.channel_space_link_store),
                |s| Arc::clone(&s.channel_space_link_store) as Arc<dyn ChannelSpaceLinkStore>,
            ),
            room_registry: shared.room_registry.clone(),
            spaces_jid: input.spaces_jid.clone(),
            muc_domain: input.muc_domain.clone(),
            permission_actor: shared.permission_actor.clone(),
            services: input.services.clone(),
            shared_ingress: Arc::clone(&self.shared_ingress),
        })
    }

    /// A runtime whose every store refuses: its services are built on a
    /// throwaway database that is closed before the runtime is handed out,
    /// so every read and write through it fails with a closed-database error
    /// (as a purged tenant's do). It is what the tenant accessors of
    /// [`WebSocketState`](crate::server::routes::websocket::WebSocketState)
    /// answer for an address at no served tenant, and for a tenant the
    /// routing table no longer serves, so such a path fails closed rather
    /// than reach another tenant's (the default tenant's) database. Its
    /// tenant id and service addresses are in `.invalid` (RFC 2606) and name
    /// no tenant.
    pub(crate) async fn closed(&self) -> anyhow::Result<Arc<TenantRuntime>> {
        let database = crate::db::Database::in_memory("closed-tenant").await?;
        let services = TenantServices::from_database(
            database.clone(),
            waddle_xmpp::ownership::SharedNodeIdentity::new(
                waddle_xmpp::ownership::NodeIdentity::local(),
            ),
        )?;
        database.close().await?;
        Ok(self.build(&TenantRuntimeInput {
            tenant_id: TenantId::parse(CLOSED_TENANT_ID)?,
            spaces_jid: BareJid::new(&["spaces.", CLOSED_TENANT_ID].concat())?,
            muc_domain: ["muc.", CLOSED_TENANT_ID].concat().parse()?,
            services: Some(Arc::new(services)),
        }))
    }

    /// Publish the deployment's ingress-side stores for the tenants that share
    /// them. Returns false if they were already bound; the first stay.
    pub(crate) fn bind_shared_ingress(&self, stores: SharedIngressStores) -> bool {
        self.shared_ingress.bind(stores)
    }

    /// Replace the bound ingress-side stores, for a test that swapped a
    /// deployment store after construction.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn rebind_shared_ingress(&self, stores: SharedIngressStores) {
        self.shared_ingress.replace(stores);
    }

    /// A registry on `shared`, serving `inputs`, that keeps this one's ingress
    /// binding: for a test that replaced a deployment object after
    /// construction.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn rebased(
        &self,
        shared: SharedTenantServices,
        inputs: &[TenantRuntimeInput],
    ) -> Self {
        let runtimes = Self {
            shared,
            shared_ingress: Arc::clone(&self.shared_ingress),
            default_tenant: self.default_tenant.clone(),
            runtimes: RwLock::new(Arc::new(HashMap::new())),
        };
        runtimes.reconcile(inputs);
        runtimes
    }

    /// The runtime of `tenant_id`, or `None` when no served tenant has it.
    pub fn get(&self, tenant_id: &TenantId) -> Option<Arc<TenantRuntime>> {
        self.snapshot().get(tenant_id).cloned()
    }

    /// The default tenant's runtime.
    pub fn default(&self) -> Option<Arc<TenantRuntime>> {
        self.get(&self.default_tenant)
    }

    /// The tenant ids served now, in no particular order.
    pub fn tenant_ids(&self) -> Vec<TenantId> {
        self.snapshot().keys().cloned().collect()
    }

    /// Bring the runtimes in line with `inputs`, the tenants served now. A
    /// runtime whose service addresses are unchanged is kept as it is, so an
    /// `Arc` a consumer holds stays current; a changed tenant is rebuilt and a
    /// tenant no longer served is dropped.
    pub(crate) fn reconcile(&self, inputs: &[TenantRuntimeInput]) -> TenantRuntimeChanges {
        let current = self.snapshot();
        let mut next = RuntimeMap::new();
        let mut changes = TenantRuntimeChanges::default();
        for input in inputs {
            match current.get(&input.tenant_id) {
                Some(existing)
                    if existing.spaces_jid == input.spaces_jid
                        && existing.muc_domain == input.muc_domain
                        && same_services(existing.services.as_ref(), input.services.as_ref()) =>
                {
                    next.insert(input.tenant_id.clone(), Arc::clone(existing));
                }
                Some(_) => {
                    next.insert(input.tenant_id.clone(), self.build(input));
                    changes.rebuilt.push(input.tenant_id.clone());
                }
                None => {
                    next.insert(input.tenant_id.clone(), self.build(input));
                    changes.added.push(input.tenant_id.clone());
                }
            }
        }
        for tenant_id in current.keys() {
            if !next.contains_key(tenant_id) {
                changes.removed.push(tenant_id.clone());
            }
        }
        if changes != TenantRuntimeChanges::default() {
            info!(
                added = changes.added.len(),
                rebuilt = changes.rebuilt.len(),
                removed = changes.removed.len(),
                "reconciled tenant runtimes"
            );
            if let Ok(mut guard) = self.runtimes.write() {
                *guard = Arc::new(next);
            }
        }
        changes
    }
}

impl AppState {
    /// The inputs of every tenant served now: the default tenant with the
    /// deployment's own service addresses, and each other active tenant of the
    /// routing table with its own.
    pub(crate) fn tenant_runtime_inputs(&self) -> Vec<TenantRuntimeInput> {
        let default_tenant = self.tenant_resolver.fallback_tenant().tenant_id;
        let own = self.tenant_own_services();
        let mut inputs = vec![TenantRuntimeInput {
            tenant_id: default_tenant.clone(),
            spaces_jid: self.spaces_jid.clone(),
            muc_domain: self.muc_domain.clone(),
            services: own.get(&default_tenant).cloned(),
        }];
        inputs.extend(
            self.tenant_resolver
                .active_tenants()
                .into_iter()
                .filter(|tenant| tenant.tenant_id != default_tenant)
                .map(|tenant| TenantRuntimeInput {
                    services: own.get(&tenant.tenant_id).cloned(),
                    tenant_id: tenant.tenant_id,
                    spaces_jid: tenant.spaces_jid,
                    muc_domain: tenant.muc_domain,
                }),
        );
        inputs
    }

    pub(crate) fn tenant_own_services(&self) -> HashMap<TenantId, Arc<TenantServices>> {
        self.tenant_services
            .read()
            .map_or_else(|_| HashMap::new(), |guard| guard.clone())
    }

    /// Open `tenant_id`'s own database-backed services through `factory`,
    /// enrolled (if it never served) and verified under this state's lineage
    /// as at startup, and give them to its runtime
    /// ([`Self::serve_tenant_services`]). The tenant must be served (the
    /// default tenant or one of the routing table); the runtime is rebuilt on
    /// the new services, so a consumer holding the old `Arc` keeps the
    /// shared ones.
    pub async fn open_tenant_services(
        &self,
        factory: &crate::server::tenant_services::TenantServicesFactory,
        tenant_id: &TenantId,
    ) -> anyhow::Result<TenantRuntimeChanges> {
        let (services, _) =
            crate::server::tenant_storage::open_verified(factory, &self.lineage_config, tenant_id)
                .await?;
        self.serve_tenant_services(tenant_id, services, &|address| {
            self.served_tenant_of(address)
        })
        .await
    }

    /// The served tenant `address` is at.
    pub(crate) fn served_tenant_of(&self, address: &BareJid) -> Option<TenantId> {
        self.tenant_resolver
            .tenant_for_jid(address)
            .map(|tenant| tenant.tenant_id)
    }

    /// Move the rows the deployment's database holds for `tenant_id` to the
    /// database of its opened `services`, then give them to its runtime
    /// (ADR-0022). `tenant_of` names the tenant an address is at. When its
    /// rows did not all move, the tenant is not given them and stays
    /// unserved: its live writes would otherwise take archive ordinals and
    /// inbox rows its older stranded rows then arrive behind.
    pub(crate) async fn serve_tenant_services(
        &self,
        tenant_id: &TenantId,
        services: TenantServices,
        tenant_of: &(dyn Fn(&BareJid) -> Option<TenantId> + Sync),
    ) -> anyhow::Result<TenantRuntimeChanges> {
        let report = crate::server::tenant_storage::move_stranded_rows_into(
            self.db_pool.global(),
            &self.lineage_config,
            &self.tenant_resolver.fallback_tenant().tenant_id,
            &[(tenant_id.clone(), &services)],
            tenant_of,
        )
        .await;
        if report.unmoved.contains(tenant_id) {
            anyhow::bail!(
                "the rows the deployment's database holds for tenant '{tenant_id}' did not all move to its own database; the tenant is not served"
            );
        }
        Ok(self.install_tenant_services(tenant_id, Arc::new(services)))
    }

    /// Give `tenant_id`'s runtime the already opened `services`.
    fn install_tenant_services(
        &self,
        tenant_id: &TenantId,
        services: Arc<TenantServices>,
    ) -> TenantRuntimeChanges {
        if let Ok(mut guard) = self.tenant_services.write() {
            guard.insert(tenant_id.clone(), services);
        }
        let changes = self.reconcile_tenant_runtimes();
        // A running server starts the tenant's ingress authority, and its
        // maintenance, now rather than at the tenant's first stanza.
        if let Some(websocket_state) = self.bound_websocket_state() {
            websocket_state.start_tenant_ingress(tenant_id);
        }
        changes
    }

    /// The default tenant's own services: `None` on a state that runs on one
    /// shared database (the in-process test harness).
    pub(crate) fn default_tenant_services(&self) -> Option<Arc<TenantServices>> {
        let default_tenant = self.tenant_resolver.fallback_tenant().tenant_id;
        self.tenant_own_services().get(&default_tenant).cloned()
    }

    /// True when `tenant_id` already has its own opened services.
    pub(crate) fn has_tenant_services(&self, tenant_id: &TenantId) -> bool {
        self.tenant_services
            .read()
            .is_ok_and(|guard| guard.contains_key(tenant_id))
    }

    /// Drop `tenant_id`'s services (the database file stays), handing back
    /// what it dropped so the caller can drain its ingress authority; its
    /// runtime follows the next reconcile.
    pub(crate) fn take_tenant_services(&self, tenant_id: &TenantId) -> Option<Arc<TenantServices>> {
        self.tenant_services
            .write()
            .ok()
            .and_then(|mut guard| guard.remove(tenant_id))
    }

    /// Rebuild every runtime from the deployment objects the state holds now,
    /// for a test that replaced one (a store, the room registry, the
    /// permission actor) after construction, as runtimes copy them when built.
    #[cfg(any(test, feature = "test-support"))]
    pub fn rebind_tenant_runtimes(&mut self) {
        let shared = SharedTenantServices {
            db: Arc::clone(&self.db_pool),
            inbox_storage: Arc::clone(&self.inbox_storage),
            pubsub_storage: Arc::clone(&self.pubsub_storage),
            spaces_metadata_store: Arc::clone(&self.spaces_metadata_store),
            channel_space_link_store: Arc::clone(&self.channel_space_link_store),
            room_registry: self.room_registry.clone(),
            permission_actor: self.permission_actor.clone(),
        };
        let rebased = self
            .tenant_runtimes
            .rebased(shared, &self.tenant_runtime_inputs());
        self.tenant_runtimes = Arc::new(rebased);
    }

    /// Bring [`Self::tenant_runtimes`] in line with the routing table now.
    pub(crate) fn reconcile_tenant_runtimes(&self) -> TenantRuntimeChanges {
        self.tenant_runtimes
            .reconcile(&self.tenant_runtime_inputs())
    }

    /// The runtime of `tenant_id`, or `None` when no served tenant has it.
    pub fn tenant_runtime(&self, tenant_id: &TenantId) -> Option<Arc<TenantRuntime>> {
        self.tenant_runtimes.get(tenant_id)
    }

    /// The runtime of the tenant `scope` administers.
    pub(crate) fn tenant_runtime_for_scope(
        &self,
        scope: &TenantScope,
    ) -> Option<Arc<TenantRuntime>> {
        self.tenant_runtime(scope.tenant.tenant_id())
    }

    /// The runtime of the tenant running the Spaces service `spaces_jid`.
    pub(crate) fn tenant_runtime_for_spaces_service(
        &self,
        spaces_jid: &BareJid,
    ) -> Option<Arc<TenantRuntime>> {
        let key = self.tenant_key_for_spaces_service(spaces_jid)?;
        self.tenant_runtime(key.tenant_id())
    }

    /// The runtime of the tenant whose account domain is `domain`.
    pub(crate) fn tenant_runtime_for_account_domain(
        &self,
        domain: &str,
    ) -> Option<Arc<TenantRuntime>> {
        let tenant = self.tenant_resolver.tenant_for_account_domain(domain)?;
        self.tenant_runtime(&tenant.tenant_id)
    }

    /// The runtime of the tenant whose accounts include `account`.
    pub(crate) fn tenant_runtime_for_account(
        &self,
        account: &BareJid,
    ) -> Option<Arc<TenantRuntime>> {
        let scope = self.tenant_scope_for_account(account)?;
        self.tenant_runtime_for_scope(&scope)
    }

    /// The runtime of the tenant running the MUC service of `room_jid`.
    pub(crate) fn tenant_runtime_for_room(&self, room_jid: &BareJid) -> Option<Arc<TenantRuntime>> {
        let key = self.tenant_key_for_room(room_jid)?;
        self.tenant_runtime(key.tenant_id())
    }

    /// The database holding the accounts of the tenant whose account domain
    /// is `domain`: its runtime's, or, before its runtime is bound, the
    /// deployment database for the default tenant. `None` for any other
    /// domain without a runtime: no other tenant's accounts are on the
    /// deployment database.
    pub(crate) fn account_db_for_domain(&self, domain: &str) -> Option<Arc<DatabasePool>> {
        if let Some(runtime) = self.tenant_runtime_for_account_domain(domain) {
            return Some(Arc::clone(&runtime.db));
        }
        (self.tenant_resolver.fallback_tenant().xmpp_domain.as_str() == domain)
            .then(|| Arc::clone(&self.db_pool))
    }

    /// Each served tenant's database, one entry per distinct database:
    /// tenants still on the deployment's share one entry, keyed by the least
    /// of their ids. Sorted by tenant. Never empty: a state with no runtime
    /// bound yet answers with the deployment database under the default
    /// tenant. Accounts and their sign-in state are on these databases
    /// (ADR-0022), so a pass with no tenant of its own (a janitor, an
    /// inventory, a startup reconciliation) walks every entry.
    pub fn served_account_dbs(&self) -> Vec<(TenantId, Arc<DatabasePool>)> {
        let mut ids = self.tenant_runtimes.tenant_ids();
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        let mut out: Vec<(TenantId, Arc<DatabasePool>)> = Vec::new();
        for id in ids {
            let Some(runtime) = self.tenant_runtime(&id) else {
                continue;
            };
            if !out.iter().any(|(_, db)| Arc::ptr_eq(db, &runtime.db)) {
                out.push((id, Arc::clone(&runtime.db)));
            }
        }
        if out.is_empty() {
            out.push((
                self.tenant_resolver.fallback_tenant().tenant_id,
                Arc::clone(&self.db_pool),
            ));
        }
        out
    }
}

/// Follow each tenants-directory reload: reconcile the runtimes with the
/// routing table until `stop` is cancelled. A single-tenant deployment has no
/// reloads, so no task is spawned.
pub(crate) fn spawn_tenant_runtime_reconciler(
    state: Arc<AppState>,
    stop: tokio_util::sync::CancellationToken,
) {
    if !state.tenant_resolver.is_multi_tenant() {
        return;
    }
    let mut updates = state.tenant_resolver.subscribe_table_updates();
    updates.mark_unchanged();
    // A reload between startup's reconcile and this subscription is marked
    // seen above, so reconcile once more against the table read after it.
    state.reconcile_tenant_runtimes();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                changed = updates.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
            state.reconcile_tenant_runtimes();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::topology::tenant_tests::multi_tenant_state;

    fn id(raw: &str) -> TenantId {
        TenantId::parse(raw).expect("tenant id")
    }

    fn input(tenant: &str, spaces: &str, muc: &str) -> TenantRuntimeInput {
        TenantRuntimeInput {
            tenant_id: id(tenant),
            spaces_jid: spaces.parse().expect("spaces jid"),
            muc_domain: muc.parse().expect("muc domain"),
            services: None,
        }
    }

    fn shared_of(state: &AppState) -> SharedTenantServices {
        SharedTenantServices {
            db: Arc::clone(&state.db_pool),
            inbox_storage: Arc::clone(&state.inbox_storage),
            pubsub_storage: Arc::clone(&state.pubsub_storage),
            spaces_metadata_store: Arc::clone(&state.spaces_metadata_store),
            channel_space_link_store: Arc::clone(&state.channel_space_link_store),
            room_registry: state.room_registry.clone(),
            permission_actor: state.permission_actor.clone(),
        }
    }

    #[tokio::test]
    async fn serves_the_default_tenant_and_shares_the_deployment_objects() {
        let state = multi_tenant_state(&[], Vec::new()).await;
        let runtime = state
            .tenant_runtimes
            .default()
            .expect("default tenant runtime");
        assert_eq!(runtime.tenant_id(), &id("localhost"));
        assert!(Arc::ptr_eq(&runtime.db, &state.db_pool));
        assert!(Arc::ptr_eq(&runtime.inbox_storage, &state.inbox_storage));
        assert_eq!(runtime.spaces_jid, state.spaces_jid);
        assert_eq!(runtime.muc_domain, state.muc_domain);
    }

    #[tokio::test]
    async fn get_returns_only_served_tenants() {
        let state = multi_tenant_state(&[], Vec::new()).await;
        assert!(state.tenant_runtime(&id("localhost")).is_some());
        assert!(state.tenant_runtime(&id("elsewhere.example")).is_none());
    }

    #[tokio::test]
    async fn reconcile_adds_rebuilds_and_removes_tenants() {
        let state = multi_tenant_state(&[], Vec::new()).await;
        let a = input("a.example", "spaces.a.example", "muc.a.example");
        let b = input("b.example", "spaces.b.example", "muc.b.example");
        let runtimes =
            TenantRuntimes::new(shared_of(&state), id("a.example"), &[a.clone(), b.clone()]);
        assert_eq!(runtimes.tenant_ids().len(), 2);
        assert_eq!(
            runtimes.default().expect("default").tenant_id(),
            &id("a.example")
        );

        let kept = runtimes.get(&id("a.example")).expect("a");
        let unchanged = runtimes.reconcile(&[a, b]);
        assert_eq!(unchanged, TenantRuntimeChanges::default());
        assert!(Arc::ptr_eq(
            &kept,
            &runtimes.get(&id("a.example")).expect("a")
        ));

        let moved = input("a.example", "spaces2.a.example", "muc.a.example");
        let changes = runtimes.reconcile(&[moved]);
        assert_eq!(changes.rebuilt, vec![id("a.example")]);
        assert_eq!(changes.removed, vec![id("b.example")]);
        assert!(changes.added.is_empty());
        assert!(runtimes.get(&id("b.example")).is_none());
        let rebuilt = runtimes.get(&id("a.example")).expect("a");
        assert!(!Arc::ptr_eq(&kept, &rebuilt));
        assert_eq!(rebuilt.spaces_jid.to_string(), "spaces2.a.example");
    }

    #[tokio::test]
    async fn a_tenant_opened_through_the_factory_gets_its_own_database() {
        use crate::server::tenant_services::TenantServicesFactory;
        let dir = tempfile::tempdir().expect("tempdir");
        let state = multi_tenant_state(&[], Vec::new()).await;
        let factory = TenantServicesFactory::new(dir.path());
        let before = state.tenant_runtime(&id("localhost")).expect("runtime");
        assert!(!before.has_own_services());
        assert!(Arc::ptr_eq(&before.db, &state.db_pool));

        let changes = state
            .open_tenant_services(&factory, &id("localhost"))
            .await
            .expect("open services");
        assert_eq!(changes.rebuilt, vec![id("localhost")]);
        let after = state.tenant_runtime(&id("localhost")).expect("runtime");
        assert!(after.has_own_services());
        assert!(!Arc::ptr_eq(&after.db, &state.db_pool));
        // The ingress-side stores come from its own services, MAM included.
        assert!(after.mam_storage().is_some());
        assert!(after.pending_delivery_storage().is_some());
        assert!(after.threads_storage().is_some());
        assert!(after.push_store().is_some());
        // A tenant on the shared objects has none until startup binds them.
        let shared_only = TenantRuntimes::new(
            shared_of(&state),
            id("b.example"),
            &[input("b.example", "spaces.b.example", "muc.b.example")],
        );
        let unbound = shared_only.get(&id("b.example")).expect("b");
        assert!(unbound.mam_storage().is_none());
        assert!(after.db.global().schema_is_baseline());
        // The room registry and permission actor are still the shared ones.
        assert_eq!(after.room_registry.id(), state.room_registry.id());
    }

    #[tokio::test]
    async fn app_state_reconcile_follows_the_routing_table() {
        let state = multi_tenant_state(&[], Vec::new()).await;
        assert_eq!(
            state.reconcile_tenant_runtimes(),
            TenantRuntimeChanges::default()
        );
    }
}
