use crate::account_coordinator::AccountAuthoritySelection;
use crate::channel_space_links::ChannelSpaceLinkStore;
#[cfg(any(test, feature = "test-support"))]
use crate::channel_space_links::InMemoryChannelSpaceLinkStore;
use crate::clustering::ClusteringHandles;
use crate::clustering::NodeLifecycle;
use crate::config::{LineageConfig, MaxWebSocketConnections};
use crate::db::lineage::DurableStore;
use crate::db::lineage::LineageRegistry;
use crate::db::lineage::LineageRegistryBuilder;
use crate::db::lineage::LineageReport;
use crate::db::lineage::LineageUuid;
use crate::db::Database;
use crate::db::DatabasePool;
use crate::permissions::PermissionActor;
use crate::server::bootstrap_membership;
use crate::server::liveness::RuntimeProgress;
use crate::sm_authority::{DurableSmSelection, DurableSmStore};
#[cfg(any(test, feature = "test-support"))]
use crate::spaces_metadata::InMemorySpacesMetadataStore;
use crate::spaces_metadata::SpacesMetadataStore;
use crate::websocket_transport::{
    IoCustodianInventory, LegacySocketAdmission, PreparedSocketAdmission, SocketAdmissionError,
};
use jid::{BareJid, DomainPart};
use kameo::actor::ActorRef;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use waddle_xmpp::identity::{CanonicalBareJid, CanonicalDomain};
use waddle_xmpp::inbox::storage::InboxStorage;
use waddle_xmpp::muc::room_registry_actor::RoomRegistryActor;
use waddle_xmpp::pubsub::PubSubStorage;
use waddle_xmpp::xep::xep0421::OccupantIdSecret;

/// Server application state
pub struct AppState {
    /// Database pool for global and per-waddle databases
    pub db_pool: Arc<DatabasePool>,
    /// Blob storage backend for file uploads (XEP-0363).
    pub blob_storage: Arc<dyn crate::storage::BlobStorage>,
    /// Shared Waddle inbox projection storage.
    pub inbox_storage: Arc<dyn InboxStorage>,
    /// Spaces metadata storage (`name`, `description`, `icon_url`) — read
    /// and written by the admin V2 `spaces:create` / `spaces:update`
    /// commands. XEP-0503 has no opinion on these human-facing fields;
    /// they live here as a Waddle-specific projection.
    pub spaces_metadata_store: Arc<dyn SpacesMetadataStore>,
    /// Channel → space link storage. Records which space (XEP-0503)
    /// owns a given channel (XEP-0045 room) so admin V2's
    /// `channels:list` `space_jid` filter can narrow results to the
    /// channels of a single space, and so `spaces:delete` can cascade
    /// destroy its linked channels.
    pub channel_space_link_store: Arc<dyn ChannelSpaceLinkStore>,
    /// Shared PubSub/PEP storage (XEP-0060/XEP-0163). Exposed on
    /// `AppState` so admin V2 `spaces:list` / `channels:list` handlers
    /// can enumerate pubsub-tree node membership without re-routing
    /// through the per-connection `ProtocolServices` graph.
    pub pubsub_storage: Arc<dyn PubSubStorage>,
    /// Actor-backed MUC room registry (XEP-0045). Exposed on `AppState`
    /// so admin V2 channel CRUD handlers (`channels:create`,
    /// `channels:update`, `channels:delete`, `channels:kick`,
    /// `channels:set-affiliation`) can issue room messages independent
    /// of any user's live WebSocket connection.
    pub room_registry: ActorRef<RoomRegistryActor>,
    /// Bare JID of the community spaces (XEP-0503) service for this
    /// deployment. Resolved from [`crate::server::XmppConfig::spaces_jid`]
    /// (env override `WADDLE_SPACES_JID`, defaulted to
    /// `spaces.<xmpp-domain>`). Admin V2 `spaces:*` handlers use this to
    /// scope pubsub-tree reads/writes.
    pub spaces_jid: BareJid,
    /// MUC (XEP-0045) service domain for this deployment. Resolved
    /// from [`crate::server::XmppConfig::muc_domain`] (env override
    /// `WADDLE_MUC_DOMAIN`, defaulted to `muc.<xmpp-domain>`). Admin V2
    /// `channels:create` constructs new managed room JIDs against this
    /// domain.
    pub muc_domain: DomainPart,
    /// Shared secret for XEP-0421 occupant-id generation.
    pub occupant_id_secret: OccupantIdSecret,
    /// Server-assigned XEP-0317 hats, shared with the room registry.
    pub server_hats: waddle_xmpp::xep::xep0317::ServerHats,
    /// Local accounts' identity-provider display names, which the server
    /// stamps as XEP-0172 `<nick/>` on their messages and room presence.
    pub account_display_names: Arc<crate::profile::AccountDisplayNames>,
    /// Shared permission actor handle.
    pub permission_actor: ActorRef<PermissionActor>,
    /// Bare JIDs of server owners (resolved from
    /// `WADDLE_SERVER_OWNER_LOCALPARTS` + the XMPP user-bearing domain at
    /// startup). Used to seed `Affiliation::Owner` rows on Spaces PubSub
    /// nodes so XEP-0060 admin operations work for these accounts.
    pub server_owner_jids: Arc<[BareJid]>,
    /// The host-grant decision for rooms that enrolled scopes manage, on
    /// every surface outside room-manifest acceptance. Built from the
    /// global database; it admits a managed room only once the replica has
    /// verified its runtime role's privileges on the store.
    pub host_grants: crate::permissions::host_grant::HostGrantGate,
    /// The S2S snapshot this replica runs, as host-grant decisions read it:
    /// peer admission, the trusted-home list and the host-policy `pkix`
    /// switch (ADR-0020 D1, D2 and D8). `None` while S2S is off. Issuance,
    /// bootstrap, repair and admission take it, with the served account
    /// domain, through [`AppState::grant_principals`].
    pub s2s_federation: Option<crate::permissions::host_grant::FederationSnapshot>,
    /// Sole typed authority for HTTP readiness and WebSocket admission.
    /// Cluster self-fencing moves it to `FencedRecovering`; an unexpected
    /// critical registry death latches `Failed` until this process exits.
    pub node_lifecycle: NodeLifecycle,
    /// Per-process capacity reserved for live and pending WebSocket connections.
    pub(crate) websocket_inventory: IoCustodianInventory,
    #[cfg(feature = "test-support")]
    pub websocket_admission_test_barriers: crate::websocket_transport::AdmissionTestBarriers,
    /// Live `ClaimStore`/node-identity handles from the clustering
    /// subsystem (ADR-0017 Phase 3 Slice 4 follow-up plumbing note), used
    /// to select and construct the Postgres-fenced `SmPersistenceStorage`
    /// at WebSocket-state build time. Both fields are `None` whenever
    /// clustering is disabled or not compiled in — see
    /// [`crate::clustering::ClusteringHandles`].
    pub clustering_claims: ClusteringHandles,
    /// Immutable database-lineage topology, published exactly once after all
    /// independently opened storage pools are available.
    pub lineage_registry: OnceLock<LineageRegistry>,
    lineage_registry_builder: Mutex<Option<LineageRegistryBuilder>>,
    pub lineage_config: LineageConfig,
    pub clustering_enabled: bool,
    /// Result of the one startup attestation pass, published exactly once by
    /// `create_websocket_state` after the registry seals. `create_router`
    /// consults it to gate Serving promotion and the janitor spawns.
    pub lineage_startup: OnceLock<LineageReport>,
    /// The report that LATCHED this node (startup-definitive or live drift
    /// detected at readiness). Preferred over `lineage_startup` in
    /// not-Serving readiness responses so the operator sees the failure
    /// that actually took the node down, not a stale startup snapshot.
    pub lineage_latched: OnceLock<LineageReport>,
    /// Which `adopt=<uuid>` list entries actually matched a durable
    /// boundary. An entry that matched nothing is an operator typo (or a
    /// boundary that no longer exists) and must fail the startup gate loudly.
    lineage_adopt_matched: Mutex<HashSet<LineageUuid>>,
    /// Runtime-progress heartbeat read by the `/health` liveness probe. The
    /// router starts its heartbeat task; liveness never touches a database.
    pub(crate) runtime_progress: Arc<RuntimeProgress>,
    /// The stream-management authority selected at startup, published once
    /// the ingress database's SM stores exist. Read it through
    /// [`Self::durable_sm`].
    durable_sm: OnceLock<DurableSmSelection>,
    /// The account-resource authority selected at startup, published with
    /// the stream-management authority. Read it through
    /// [`Self::account_authority`].
    account_authority: OnceLock<AccountAuthoritySelection>,
    /// The gate of the host-grant attachment, published when the ingress
    /// authority is opened on PostgreSQL. Readiness fails while it has not
    /// verified an authority that changed under the running replica.
    pub(crate) host_grant_gate:
        OnceLock<Arc<crate::permissions::host_grant::HostGrantAttachmentGate>>,
    /// The WebSocket state built over this state, bound once it exists. A
    /// write made outside a session's request (an admin command that takes
    /// a room out of a Space) notifies the node's subscribers through it,
    /// as the session's own request would. While unbound such a write
    /// notifies nobody.
    notifications: OnceLock<std::sync::Weak<crate::server::routes::websocket::WebSocketState>>,
    /// Shared broker-role [`waddle_broker_core::permission::PermissionBackend`]
    /// (e.g. OpenFGA) backing both `BrokerAdmissionService` and
    /// `ServerTenantRegistry` when configured.
    pub broker_permission_backend:
        Option<Arc<dyn waddle_broker_core::permission::PermissionBackend>>,
    /// Multi-tenant Turso [`crate::db::tenant_registry::ServerTenantRegistry`]
    /// initialized when `WADDLE_DB_DRIVER=turso` or `WADDLE_TURSO_DATA_DIR` is set.
    pub tenant_registry: Option<Arc<crate::db::tenant_registry::ServerTenantRegistry>>,
    /// Strict `Host`-derived multi-tenant resolver shared across HTTP, CORS, and
    /// WebSocket handlers.
    pub tenant_resolver: Arc<crate::server::tenant_routing::TenantHostResolver>,
    /// Startup broker credential custody service, published once the
    /// extension inference host is wired.
    broker_custody: OnceLock<Arc<waddle_broker::custody::BrokerCustodyService>>,
}

impl AppState {
    /// Bind the WebSocket state that notifies the subscribers of writes
    /// made outside a session's request ([`Self::notify_space_retracted`]).
    /// The first binding stays.
    pub(crate) fn bind_notifications(
        &self,
        websocket_state: &Arc<crate::server::routes::websocket::WebSocketState>,
    ) {
        let _ = self.notifications.set(Arc::downgrade(websocket_state));
    }

    /// Tell the subscribers of the Space `node` that its item `item_id`
    /// was retracted, as a session's retract of it does (XEP-0060
    /// §7.2.2.1; a Space node's `pubsub#notify_retract` is on): those at
    /// other servers through the Spaces host's notification task. Call it
    /// once the retraction stands. Nothing is sent while no WebSocket state
    /// is bound.
    pub(crate) async fn notify_space_retracted(&self, node: &str, item_id: &str) {
        use crate::server::routes::websocket::handlers::pubsub_fanout;
        let Some(websocket_state) = self.notifications.get().and_then(std::sync::Weak::upgrade)
        else {
            return;
        };
        let request = pubsub_fanout::FanOutRetractRequest {
            owner: &self.spaces_jid,
            node,
            item_id,
        };
        pubsub_fanout::fan_out_service_retract(&websocket_state, request, false).await;
    }
}

impl AppState {
    /// Test-only default constructor — uses a disabled media backend
    /// and the filesystem blob storage from `WADDLE_UPLOAD_DIR`.
    /// Production code should call [`Self::new_with_deps`] so each
    /// dependency is explicit.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(db_pool: Arc<DatabasePool>) -> Self {
        use kameo::actor::Spawn;
        use std::str::FromStr;
        use waddle_xmpp::pubsub::InMemoryPubSubStorage;
        use waddle_xmpp::xep::xep0421::OccupantIdSecret;

        let blob_storage = crate::storage::build_blob_storage()
            .unwrap_or_else(|e| panic!("failed to initialize blob storage: {e}"));
        let permission_actor = PermissionActor::spawn(PermissionActor::new_for_tests(Arc::new(
            db_pool.global().clone(),
        )));
        let muc_domain = DomainPart::from_str("muc.localhost")
            .expect("test MUC domain 'muc.localhost' parses as DomainPart");
        let occupant_id_secret =
            OccupantIdSecret::try_new(b"test-occupant-id-secret-32-bytes-long".to_vec())
                .expect("test occupant-id secret meets length floor");
        let server_hats = waddle_xmpp::xep::xep0317::ServerHats::default();
        let room_registry = RoomRegistryActor::spawn(
            RoomRegistryActor::new(muc_domain.to_string(), occupant_id_secret.clone())
                .with_server_hats(server_hats.clone()),
        );
        let spaces_jid: BareJid = "spaces.localhost"
            .parse()
            .expect("test spaces JID 'spaces.localhost' parses as BareJid");
        let state = Self::new_with_deps(AppStateDeps {
            db_pool,
            blob_storage,
            inbox_storage: Arc::new(waddle_xmpp::inbox::storage::InMemoryInboxStorage::new()),
            spaces_metadata_store: Arc::new(InMemorySpacesMetadataStore::new()),
            channel_space_link_store: Arc::new(InMemoryChannelSpaceLinkStore::new()),
            pubsub_storage: Arc::new(InMemoryPubSubStorage::new()),
            room_registry,
            spaces_jid,
            muc_domain,
            occupant_id_secret,
            server_hats,
            permission_actor,
            server_owner_jids: Arc::from(Vec::<BareJid>::new()),
            node_lifecycle: NodeLifecycle::new(),
            max_websocket_connections: MaxWebSocketConnections::default(),
            clustering_claims: ClusteringHandles::default(),
            lineage_config: LineageConfig::default(),
            clustering_enabled: false,
        });
        let _ = state.lineage_registry.set(LineageRegistry::new(Vec::new()));
        state
    }

    /// Construct an `AppState` from its explicit dependencies. Callers
    /// pass [`AppStateDeps`] so adding a new dependency does not widen
    /// the constructor signature.
    pub fn new_with_deps(deps: AppStateDeps) -> Self {
        let AppStateDeps {
            db_pool,
            blob_storage,
            inbox_storage,
            spaces_metadata_store,
            channel_space_link_store,
            pubsub_storage,
            room_registry,
            spaces_jid,
            muc_domain,
            occupant_id_secret,
            server_hats,
            permission_actor,
            server_owner_jids,
            node_lifecycle,
            max_websocket_connections,
            clustering_claims,
            lineage_config,
            clustering_enabled,
        } = deps;
        let host_grants =
            crate::permissions::host_grant::HostGrantGate::new(db_pool.global().clone());
        let account_display_names = Arc::new(crate::profile::AccountDisplayNames::new(
            db_pool.global_actor().clone(),
        ));
        let fallback_domain = muc_domain
            .as_str()
            .strip_prefix("muc.")
            .and_then(|d| <DomainPart as std::str::FromStr>::from_str(d).ok())
            .unwrap_or_else(|| {
                <DomainPart as std::str::FromStr>::from_str("localhost").expect("localhost domain")
            });
        let fallback_tenant_id = waddle_broker_core::identity::TenantId::parse(
            fallback_domain.as_str(),
        )
        .unwrap_or_else(|_| {
            waddle_broker_core::identity::TenantId::parse("localhost").expect("localhost tenant id")
        });
        let fallback_base = url::Url::parse(&format!("http://{}", fallback_domain.as_str()))
            .expect("valid fallback base URL");
        let fallback_ws = url::Url::parse(&format!("ws://{}/ws", fallback_domain.as_str()))
            .expect("valid fallback ws URL");
        let tenant_resolver = Arc::new(
            crate::server::tenant_routing::TenantHostResolver::single_tenant(
                crate::server::tenant_routing::ResolvedTenant {
                    tenant_id: fallback_tenant_id,
                    canonical_host: fallback_domain.as_str().to_owned(),
                    public_base_url: fallback_base,
                    public_ws_url: fallback_ws,
                    xmpp_domain: fallback_domain,
                    muc_domain: muc_domain.clone(),
                    spaces_jid: spaces_jid.clone(),
                    owners: Vec::new(),
                    cors_origins: Vec::new(),
                },
            ),
        );
        Self {
            db_pool,
            blob_storage,
            inbox_storage,
            spaces_metadata_store,
            channel_space_link_store,
            pubsub_storage,
            room_registry,
            spaces_jid,
            muc_domain,
            occupant_id_secret,
            server_hats,
            account_display_names,
            permission_actor,
            server_owner_jids,
            host_grants,
            s2s_federation: None,
            node_lifecycle,
            websocket_inventory: IoCustodianInventory::new(max_websocket_connections.get())
                .expect("validated WebSocket capacity is positive"),
            #[cfg(feature = "test-support")]
            websocket_admission_test_barriers: Default::default(),
            clustering_claims,
            lineage_registry: OnceLock::new(),
            lineage_registry_builder: Mutex::new(Some(LineageRegistryBuilder::default())),
            lineage_config,
            clustering_enabled,
            lineage_startup: OnceLock::new(),
            lineage_latched: OnceLock::new(),
            host_grant_gate: OnceLock::new(),
            notifications: OnceLock::new(),
            lineage_adopt_matched: Mutex::new(HashSet::new()),
            runtime_progress: Arc::new(RuntimeProgress::new()),
            durable_sm: OnceLock::new(),
            account_authority: OnceLock::new(),
            broker_permission_backend: None,
            tenant_registry: None,
            tenant_resolver,
            broker_custody: OnceLock::new(),
        }
    }

    /// Returns the startup [`waddle_broker::custody::BrokerCustodyService`] if
    /// the broker inference host has been armed.
    pub fn broker_custody(&self) -> Option<&Arc<waddle_broker::custody::BrokerCustodyService>> {
        self.broker_custody.get()
    }

    /// Publishes the startup [`waddle_broker::custody::BrokerCustodyService`]
    /// once the broker runtime has been constructed.
    pub(crate) fn set_broker_custody(
        &self,
        custody: Arc<waddle_broker::custody::BrokerCustodyService>,
    ) {
        let _ = self.broker_custody.set(custody);
    }
}

/// The lifecycle generation and identity revision tied to their AppState.
/// No inventory slot is held until `reserve` runs after upgrade parsing.
pub(crate) struct WebSocketAdmissionGate<'a> {
    state: &'a AppState,
    prepared: PreparedSocketAdmission,
}

impl WebSocketAdmissionGate<'_> {
    pub(crate) fn reserve(
        self,
        process_stop: CancellationToken,
    ) -> Result<LegacySocketAdmission, SocketAdmissionError> {
        Ok(self
            .prepared
            .reserve(
                &self.state.websocket_inventory,
                process_stop,
                CancellationToken::new(),
            )?
            .into_legacy())
    }
}

impl AppState {
    /// Whose host grants this replica honours when it serves accounts of
    /// `account_domain`: that domain and the S2S snapshot it runs. Every
    /// issuance, bootstrap, repair and admission path builds its policy from
    /// this one value (ADR-0020 D8).
    pub fn grant_principals(
        &self,
        account_domain: CanonicalDomain,
    ) -> crate::permissions::host_grant::PrincipalPolicy {
        let co_hosted = self.co_hosted_federation_homes(&account_domain);
        crate::permissions::host_grant::PrincipalPolicy::new(
            crate::permissions::host_grant::ServedAccountDomains::new([account_domain]),
            self.s2s_federation.clone(),
        )
        .with_co_hosted(co_hosted)
    }

    /// The account domains of the tenants this process hosts that federate
    /// with the tenant whose accounts live at `account_domain`: their
    /// accounts reach that tenant's federated rooms as remote principals.
    /// Read from the live routing table, so a manifest change applies to
    /// the next decision.
    pub fn co_hosted_federation_homes(
        &self,
        account_domain: &CanonicalDomain,
    ) -> Vec<CanonicalDomain> {
        let Some(tenant) = self
            .tenant_resolver
            .co_hosted_tenant_for_domain(account_domain.as_str())
        else {
            return Vec::new();
        };
        self.tenant_resolver
            .co_hosted_peers(&tenant.tenant_id)
            .into_iter()
            .filter_map(|peer| CanonicalDomain::parse_canonical(peer.xmpp_domain.as_str()).ok())
            .collect()
    }

    /// The tenant whose authorization store decides about the resources of
    /// the service at `domain`: a room of its MUC service, a Space of its
    /// Spaces service, the deployment object of its account domain. Every
    /// permission operation about such a resource names this tenant
    /// ([`crate::permissions::ForTenant`]), whichever tenant the account
    /// that asks belongs to. A single-tenant deployment decides every
    /// resource in its one store; a multi-tenant deployment refuses a
    /// resource no active tenant serves.
    pub fn authz_tenant_for_domain(
        &self,
        domain: &str,
    ) -> Result<waddle_broker_core::identity::TenantId, crate::permissions::PermissionError> {
        self.tenant_resolver
            .tenant_for_resource_domain(domain)
            .map(|tenant| tenant.tenant_id)
            .ok_or(crate::permissions::PermissionError::UnknownTenant)
    }

    /// [`Self::authz_tenant_for_domain`] of the resource at `address` (a room
    /// JID, a Spaces service JID).
    pub fn authz_tenant_for(
        &self,
        address: &BareJid,
    ) -> Result<waddle_broker_core::identity::TenantId, crate::permissions::PermissionError> {
        self.authz_tenant_for_domain(address.domain().as_str())
    }

    /// The account domain whose accounts are local principals of decisions
    /// about resources at `domain`: on a multi-tenant deployment the account
    /// domain of the tenant that serves `domain`, so that the account of
    /// any other tenant is a remote principal there; on a single-tenant
    /// deployment `single_tenant_domain`, the deployment's own. `None` for
    /// a domain no tenant serves or a domain that is not canonical, which
    /// decides nothing: callers fail closed.
    pub fn resource_account_domain(
        &self,
        domain: &str,
        single_tenant_domain: &str,
    ) -> Option<CanonicalDomain> {
        if !self.tenant_resolver.is_multi_tenant() {
            return CanonicalDomain::parse_canonical(single_tenant_domain).ok();
        }
        let tenant = self.tenant_resolver.tenant_for_resource_domain(domain)?;
        CanonicalDomain::parse_canonical(tenant.xmpp_domain.as_str()).ok()
    }

    /// The owners of the tenant that serves `domain`, as bare JIDs of its
    /// account domain. A multi-tenant deployment reads them from the
    /// tenant's manifest (`owners`) in the live routing table, so a manifest
    /// change applies to the next decision; a tenant has no owner of another
    /// tenant. A single-tenant deployment's owners are the configured
    /// server owners ([`Self::server_owner_jids`]). Empty for a domain no
    /// tenant serves.
    pub fn tenant_owner_jids(&self, domain: &str) -> Vec<BareJid> {
        if !self.tenant_resolver.is_multi_tenant() {
            return self.server_owner_jids.to_vec();
        }
        let Some(tenant) = self.tenant_resolver.tenant_for_resource_domain(domain) else {
            return Vec::new();
        };
        let Ok(account_domain) = CanonicalDomain::parse_canonical(tenant.xmpp_domain.as_str())
        else {
            return Vec::new();
        };
        tenant
            .owners
            .iter()
            .filter_map(|localpart| {
                match CanonicalBareJid::from_parts(localpart, &account_domain) {
                    Ok(jid) => Some(jid.into_bare_jid()),
                    Err(error) => {
                        warn!(
                            tenant = %tenant.tenant_id,
                            localpart = %localpart,
                            %error,
                            "skipping an invalid tenant owner localpart",
                        );
                        None
                    }
                }
            })
            .collect()
    }

    /// Whether a room created now starts with its `federated` setting on:
    /// the deployment default of the S2S snapshot this replica runs
    /// (`host_policy.federate_new_rooms`), and off while S2S is off.
    pub fn federates_new_rooms(&self) -> bool {
        self.s2s_federation
            .as_ref()
            .is_some_and(crate::permissions::host_grant::FederationSnapshot::federates_new_rooms)
    }

    #[cfg(feature = "test-support")]
    pub fn websocket_inventory_for_test(&self) -> &IoCustodianInventory {
        &self.websocket_inventory
    }

    /// Bind preliminary admission and the eventual capacity hold to this state.
    pub(crate) fn websocket_admission_gate(
        &self,
    ) -> Result<WebSocketAdmissionGate<'_>, SocketAdmissionError> {
        let prepared = if self.clustering_enabled {
            let source = self
                .clustering_claims
                .node_identity
                .as_ref()
                .ok_or(SocketAdmissionError::MissingClusterIdentity)?;
            PreparedSocketAdmission::clustered(&self.node_lifecycle, source)?
        } else {
            PreparedSocketAdmission::standalone(&self.node_lifecycle)?
        };
        Ok(WebSocketAdmissionGate {
            state: self,
            prepared,
        })
    }

    /// The durable stream-management store startup selected. `None` before
    /// startup publishes it; resumable enables and resumes are then refused.
    pub fn durable_sm(&self) -> Option<&Arc<DurableSmStore>> {
        self.durable_sm.get().map(DurableSmSelection::store)
    }

    /// Publish the startup selection. Returns false if one was already
    /// published; the first selection stays in force.
    pub(crate) fn publish_durable_sm(&self, selection: DurableSmSelection) -> bool {
        self.durable_sm.set(selection).is_ok()
    }

    /// The account-resource authority startup selected. Before startup
    /// publishes it this is [`AccountAuthoritySelection::Unselected`], which
    /// serves no account.
    pub fn account_authority(&self) -> &AccountAuthoritySelection {
        static UNSELECTED: AccountAuthoritySelection = AccountAuthoritySelection::Unselected;
        self.account_authority.get().unwrap_or(&UNSELECTED)
    }

    /// Publish the startup selection. Returns false if one was already
    /// published; the first selection stays in force.
    pub(crate) fn publish_account_authority(&self, selection: AccountAuthoritySelection) -> bool {
        self.account_authority.set(selection).is_ok()
    }

    pub fn register_lineage_database(&self, store: DurableStore, database: Database) {
        if let Ok(mut builder) = self.lineage_registry_builder.lock() {
            if let Some(builder) = builder.as_mut() {
                builder.register_database(store, database);
            }
        }
    }

    pub fn register_lineage_probe(
        &self,
        store: DurableStore,
        attestor: Arc<dyn crate::db::lineage::LineageAttestor>,
    ) {
        if let Ok(mut builder) = self.lineage_registry_builder.lock() {
            if let Some(builder) = builder.as_mut() {
                builder.register_probe(store, attestor);
            }
        }
    }

    pub fn register_lineage_control_plane(&self, store: DurableStore, database: Database) {
        if let Ok(mut builder) = self.lineage_registry_builder.lock() {
            if let Some(builder) = builder.as_mut() {
                builder.register_control_plane(store, database);
            }
        }
    }

    pub fn register_lineage_alias(&self, store: DurableStore, of: DurableStore) {
        if let Ok(mut builder) = self.lineage_registry_builder.lock() {
            if let Some(builder) = builder.as_mut() {
                builder.register_alias(store, of);
            }
        }
    }

    pub fn register_lineage_ephemeral(&self, store: DurableStore) {
        if let Ok(mut builder) = self.lineage_registry_builder.lock() {
            if let Some(builder) = builder.as_mut() {
                builder.register_ephemeral(store);
            }
        }
    }

    pub fn note_lineage_adopt_match(&self, matched: LineageUuid) {
        if let Ok(mut set) = self.lineage_adopt_matched.lock() {
            set.insert(matched);
        }
    }

    /// `adopt=` list entries that matched no boundary this run. Non-empty is
    /// NOT a readiness failure: after a successful adoption (or a pod restart
    /// while the one-shot action is still rendered) every row verifies and
    /// the replayed action legitimately matches nothing; a genuine restore
    /// that still needs adoption keeps failing attestation on its own
    /// identity mismatch. The startup gate logs these loudly instead.
    pub fn lineage_adopt_unmatched(&self) -> Vec<LineageUuid> {
        let Some(crate::db::lineage::LineageAction::Adopt(expected)) =
            self.lineage_config.action.as_ref()
        else {
            return Vec::new();
        };
        let matched = self
            .lineage_adopt_matched
            .lock()
            .map(|set| set.clone())
            .unwrap_or_default();
        expected
            .iter()
            .filter(|uuid| !matched.contains(uuid))
            .copied()
            .collect()
    }

    pub fn seal_lineage_registry(&self) {
        let registry = self
            .lineage_registry_builder
            .lock()
            .ok()
            .and_then(|mut builder| builder.take().map(LineageRegistryBuilder::seal));
        if let Some(registry) = registry {
            let _ = self.lineage_registry.set(registry);
        }
    }
}

/// Explicit `AppState` dependency bundle. Construction grouped into a
/// single struct so adding a new dependency does not widen the
/// `new_with_deps` argument list (clippy `too_many_arguments`).
pub struct AppStateDeps {
    pub db_pool: Arc<DatabasePool>,
    pub blob_storage: Arc<dyn crate::storage::BlobStorage>,
    pub inbox_storage: Arc<dyn InboxStorage>,
    pub spaces_metadata_store: Arc<dyn SpacesMetadataStore>,
    pub channel_space_link_store: Arc<dyn ChannelSpaceLinkStore>,
    pub pubsub_storage: Arc<dyn PubSubStorage>,
    pub room_registry: ActorRef<RoomRegistryActor>,
    pub spaces_jid: BareJid,
    pub muc_domain: DomainPart,
    pub occupant_id_secret: OccupantIdSecret,
    pub server_hats: waddle_xmpp::xep::xep0317::ServerHats,
    pub permission_actor: ActorRef<PermissionActor>,
    pub server_owner_jids: Arc<[BareJid]>,
    pub node_lifecycle: NodeLifecycle,
    pub max_websocket_connections: MaxWebSocketConnections,
    pub clustering_claims: ClusteringHandles,
    pub lineage_config: LineageConfig,
    pub clustering_enabled: bool,
}

/// Resolve `WADDLE_SERVER_OWNER_LOCALPARTS` localparts into bare JIDs against
/// `xmpp_domain`, each built exactly from its parts under the identity
/// profile, never folded onto another account. The localparts are canonical
/// ([`bootstrap_membership::BootstrapMembershipConfig::try_from_env`]) and
/// startup refuses a non-canonical domain; an address that still cannot be
/// built produces a `warn!` and is skipped.
pub fn resolve_server_owner_jids(
    config: &bootstrap_membership::BootstrapMembershipConfig,
    xmpp_domain: &str,
) -> Arc<[BareJid]> {
    let domain = match CanonicalDomain::parse_canonical(xmpp_domain) {
        Ok(domain) => domain,
        Err(error) => {
            warn!(
                %error,
                "skipping server-owner spaces affiliation seeding: the XMPP domain is not canonical",
            );
            return Arc::from(Vec::new());
        }
    };
    let mut jids = Vec::new();
    for localpart in config.owner_localparts() {
        match CanonicalBareJid::from_parts(localpart, &domain) {
            Ok(jid) => jids.push(jid.into_bare_jid()),
            Err(error) => warn!(
                localpart = %localpart,
                %error,
                "skipping invalid server-owner localpart for spaces affiliation seeding",
            ),
        }
    }
    Arc::from(jids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{DatabaseConfig, DatabasePool, MigrationRunner, PoolConfig};

    #[tokio::test]
    async fn cancelling_a_legacy_admission_owner_releases_its_capacity_hold() {
        let db_pool = DatabasePool::try_new(DatabaseConfig::default(), PoolConfig)
            .await
            .expect("db pool");
        MigrationRunner::global()
            .run(db_pool.global())
            .await
            .expect("migrations");
        let state = Arc::new(AppState::new(Arc::new(db_pool)));
        let task_state = Arc::clone(&state);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let owner = tokio::spawn(async move {
            let admission = task_state
                .websocket_admission_gate()
                .expect("gate")
                .reserve(CancellationToken::new())
                .expect("reservation");
            ready_tx.send(()).expect("notify test");
            std::future::pending::<()>().await;
            drop(admission);
        });
        ready_rx.await.expect("owner reserved");
        assert_eq!(state.websocket_inventory.len(), 1);
        owner.abort();
        assert!(owner.await.expect_err("task aborted").is_cancelled());
        assert!(state.websocket_inventory.is_empty());
    }

    #[tokio::test]
    async fn new_with_deps_populates_admin_v2_dependencies() {
        let db_pool = DatabasePool::try_new(DatabaseConfig::default(), PoolConfig)
            .await
            .expect("db pool");
        MigrationRunner::global()
            .run(db_pool.global())
            .await
            .expect("migrations");
        let state = AppState::new(Arc::new(db_pool));

        // pubsub_storage and room_registry are concrete handles — their
        // mere existence is the contract, since admin V2 talks to them
        // via the trait / actor protocol.
        assert!(Arc::strong_count(&state.pubsub_storage) >= 1);
        assert!(
            state.room_registry.is_alive(),
            "room registry actor should be live immediately after spawn"
        );
        assert_eq!(state.spaces_jid.to_string(), "spaces.localhost");
        assert_eq!(state.muc_domain.as_str(), "muc.localhost");
    }
}
