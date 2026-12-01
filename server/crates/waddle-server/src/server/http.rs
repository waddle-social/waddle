use crate::auth::directory::ACCOUNT_KEY_BACKFILL_INTERVAL;
use crate::call_teardown_outbox::CallTeardownIntent;
use crate::call_teardown_outbox::CallTeardownOutboxStore;
use crate::call_teardown_outbox::CallTeardownPersistenceSupervisor;
#[cfg(feature = "clustering")]
use crate::clustering::allowlist::PostgresAllowlistStore;
#[cfg(feature = "clustering")]
use crate::clustering::resume_asker::SwarmRemoteResumeAsker;
#[cfg(feature = "clustering")]
use crate::clustering::route_bridge::OrderedRelayDeliveryServices;
use crate::clustering::ClusteringHandles;
use crate::config::DatabaseRuntimeConfig;
use crate::config::ServerConfig;
use crate::db::actor::GetDatabase;
use crate::db::blocking::DatabaseBlockingStorage;
use crate::db::lineage::DurableStore;
use crate::db::lineage::LineageReport;
use crate::db::lineage::PgIdentity;
use crate::db::Database;
use crate::db::DatabaseDriver;
use crate::destination::FederationDisabled;
use crate::dnd_projection::DndProjectionStore;
use crate::dnd_reader::PepDndReader;
use crate::inbox::DatabaseInboxStorage;
use crate::ingress::IngressAuthority;
#[cfg(feature = "clustering")]
use crate::ingress::IngressStartupError;
use crate::mam_runtime::DatabaseMamStorage;
use crate::notification_activity::NotificationActivityStore;
use crate::notification_outbox::NotificationOutboxStore;
use crate::notification_settings_projection::NotificationSettingsProjectionStore;
use crate::pending_delivery::DatabasePendingDeliveryStorage;
use crate::pep_feed_bridge::PepFeedBridge;
use crate::profile::FetchPolicy;
use crate::profile::ProfileLockMap;
use crate::profile::ProfilePublishDeps;
use crate::pubsub::DatabasePubSubStorage;
use crate::push_registrations::DatabasePushRegistrationStore;
use crate::push_service::vapid_storage::VapidStorage;
use crate::push_service::DatabasePushServiceStore;
use crate::room_effect_outbox::RoomEffectArmSupervisor;
use crate::room_effect_outbox::RoomEffectOutboxStore;
use crate::room_observation::RoomObservationActors;
use crate::server::bootstrap_membership::BootstrapMembershipConfig;
use crate::server::caps_resolution::CapsResolver;
use crate::server::extension_bot_avatar::BotAvatars;
use crate::server::extension_commands::{tenant_extensions, ServerExtensionCommands};
use crate::server::extension_host_adapter;
use crate::server::extension_host_tools::DeferredExtensionHostTools;
use crate::server::extension_inference_host::DeferredExtensionInferenceHost;
use crate::server::health::{
    configure_cors, detailed_health_handler, health_handler, metrics_handler, readiness_handler,
};
use crate::server::liveness::spawn_runtime_progress_heartbeat;
use crate::server::profile_publish_route::TestSeamAuth;
use crate::server::routes;
use crate::server::routes::auth::AuthState;
use crate::server::routes::extension_webhooks::ProviderDispatchTracker;
use crate::server::routes::extension_webhooks::ProviderIngressRegistry;
use crate::server::routes::uploads::UploadState;
use crate::server::routes::websocket::DmPinStore;
use crate::server::routes::websocket::PendingLocalMucDepartures;
use crate::server::routes::websocket::RemoteMucMemberships;
use crate::server::routes::websocket::ResolverAffiliationSyncScheduler;
use crate::server::routes::websocket::{
    ProtocolServices, WebSocketDeps, WebSocketState, XmppServiceDomains,
};
use crate::server::session_janitors::{
    spawn_auth_state_janitor, spawn_call_teardown_outbox_janitor,
    spawn_critical_registry_supervisor, spawn_destroy_completion_janitor,
    spawn_graceful_shutdown_drain, spawn_notification_outbox_janitor, spawn_orphan_reaper_janitor,
    spawn_pending_delivery_claim_janitor, spawn_push_service_publish_job_janitor,
    spawn_room_dormancy_janitor, spawn_room_effect_outbox_janitor, spawn_sm_expiry_janitor,
    spawn_user_actor_reaper,
};
use crate::server::tenant_extensions::TenantExtensionsInput;
use crate::server::topology::bootstrap_fresh_xmpp_topology;
use crate::server::trace::{attach_http_route_template, make_request_span, observe_http_response};
use crate::server::{AppState, MamOwnerClaimHandoff, ResolvedXmppDatabaseUrl, XmppConfig};
use crate::threads::storage::InboxBackedThreadsStorage;
use crate::vcard::VCardStore;
use anyhow::{Context, Result};
use axum::routing::get;
use axum::{middleware, Router};
use rustls_acme::tower::TowerHttp01ChallengeService;
use std::future::IntoFuture as _;
use std::sync::Arc;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};
use waddle_xmpp::mam::{MamStorage, SqlxMamStorage};
use waddle_xmpp::registry::ConnectionRegistry;

pub(crate) struct HttpServerDeps {
    pub(crate) state: Arc<AppState>,
    pub(crate) server_config: ServerConfig,
    pub(crate) xmpp_config: XmppConfig,
    pub(crate) mam_storage: Arc<dyn MamStorage>,
    /// Concrete `DatabasePubSubStorage` handle built once in
    /// `start_with_config`. Threaded down here so the notification
    /// settings projection can attach to the same SQL database without
    /// re-opening it. The trait-object view lives on
    /// [`AppState::pubsub_storage`] for the rest of the WebSocket graph.
    pub(crate) pubsub_database_storage: Arc<DatabasePubSubStorage>,
    pub(crate) owner_outbox: Option<NotificationOutboxStore>,
    pub(crate) acme_http01_challenge_service: Option<TowerHttp01ChallengeService>,
    pub(crate) listener: tokio::net::TcpListener,
    /// Ecdysis shutdown view: carries the stop token that gates the
    /// graceful_shutdown closure and mints per-connection guards in
    /// the WebSocket accept path (issue #1091).
    pub(crate) shutdown_handle: waddle_ecdysis::ShutdownHandle,
    /// Q6 graceful-shutdown drain completion signal — fired by the
    /// drain task when it finishes promoting unacked queues. The
    /// HTTP server's graceful_shutdown closure waits on this after
    /// stop_token cancels so the runtime doesn't tear down mid-drain.
    pub(crate) drain_complete: Arc<tokio::sync::Notify>,
    pub(crate) sm_drain_complete: tokio_util::sync::CancellationToken,
    pub(crate) connections_drained: Arc<std::sync::atomic::AtomicBool>,
    /// The one enclosing shutdown deadline (#2046 W1.10).
    pub(crate) shutdown_deadline: crate::shutdown_deadline::ShutdownDeadline,
    /// The S2S router, present exactly when S2S is enabled.
    pub(crate) s2s_router: Option<crate::s2s::route::S2sRouter>,
}

const HTTP_FORCED_EXIT_MARGIN: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug)]
struct LiveKitAdminFailureObserver;

impl waddle_sfu::AdminCallObserver for LiveKitAdminFailureObserver {
    fn admin_call_failed(&self, op: waddle_sfu::AdminOp) {
        let op = match op {
            waddle_sfu::AdminOp::DeleteRoom => {
                waddle_xmpp::telemetry::attributes::AdminOp::DeleteRoom
            }
            waddle_sfu::AdminOp::RemoveParticipant => {
                waddle_xmpp::telemetry::attributes::AdminOp::RemoveParticipant
            }
            waddle_sfu::AdminOp::UpdateParticipant => {
                waddle_xmpp::telemetry::attributes::AdminOp::UpdateParticipant
            }
            waddle_sfu::AdminOp::ListRooms => {
                waddle_xmpp::telemetry::attributes::AdminOp::ListRooms
            }
            waddle_sfu::AdminOp::RoomOccupancy => {
                waddle_xmpp::telemetry::attributes::AdminOp::RoomOccupancy
            }
        };
        waddle_xmpp::telemetry::call::increment_admin_call_failed(op);
    }
}

/// The HTTP server's absolute exit point: its drain stage plus a small
/// margin, never past the enclosing shutdown deadline (#2046 W1.10).
fn http_forced_exit_at(
    shutdown: crate::shutdown_deadline::StartedShutdown,
) -> tokio::time::Instant {
    (shutdown.drain_deadline() + HTTP_FORCED_EXIT_MARGIN).min(shutdown.deadline())
}

async fn await_http_server_or_forced_exit<F, T>(
    server: F,
    stop_token: tokio_util::sync::CancellationToken,
    shutdown_deadline: crate::shutdown_deadline::ShutdownDeadline,
) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(server);
    tokio::select! {
        result = server.as_mut() => Some(result),
        _ = async {
            stop_token.cancelled().await;
            tokio::time::sleep_until(http_forced_exit_at(shutdown_deadline.start())).await;
        } => None,
    }
}

/// Start the HTTP server with graceful shutdown support.
pub(crate) async fn start_http_server(deps: HttpServerDeps) -> Result<()> {
    let HttpServerDeps {
        state,
        server_config,
        xmpp_config,
        mam_storage,
        pubsub_database_storage,
        owner_outbox,
        acme_http01_challenge_service,
        listener,
        shutdown_handle,
        drain_complete,
        sm_drain_complete,
        shutdown_deadline,
        connections_drained,
        s2s_router,
    } = deps;

    let stop_token = shutdown_handle.stop_token();
    let force_stop_token = stop_token.clone();
    let http_shutdown_deadline = shutdown_deadline.clone();
    let app = create_router(RouterDeps {
        state,
        server_config,
        xmpp_config,
        mam_storage,
        pubsub_database_storage,
        owner_outbox,
        acme_http01_challenge_service,
        shutdown_handle,
        drain_complete: drain_complete.clone(),
        sm_drain_complete: sm_drain_complete.clone(),
        connections_drained,
        shutdown_deadline: shutdown_deadline.clone(),
        s2s_router,
    })
    .await;
    let app = match app {
        Ok(app) => app,
        Err(error) => {
            // No Q6 task exists if router construction failed. Release the
            // node-lease shutdown gate so startup errors still exit promptly.
            sm_drain_complete.cancel();
            return Err(error);
        }
    };

    let addr = listener.local_addr()?;
    info!("Starting Axum HTTP server on {}", addr);

    // When WADDLE_HTTP_PORT_FILE is set, write the bound port so test
    // harnesses can discover it after binding to port 0.
    if let Ok(path) = std::env::var("WADDLE_HTTP_PORT_FILE") {
        if let Err(e) = tokio::fs::write(&path, addr.port().to_string()).await {
            warn!(path = %path, error = %e, "Failed to write HTTP port file");
        }
    }

    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            stop_token.cancelled().await;
            info!("HTTP server received shutdown signal; awaiting SM Q6 drain");
            if tokio::time::timeout_at(
                http_shutdown_deadline.start().drain_deadline(),
                drain_complete.notified(),
            )
            .await
            .is_err()
            {
                warn!(
                    timeout_secs = http_shutdown_deadline.budget().drain().as_secs(),
                    "HTTP server: SM drain notification timed out; forcing connection drain"
                );
            } else {
                info!("HTTP server: SM drain complete; draining connections");
            }
        })
        .into_future();
    match await_http_server_or_forced_exit(server, force_stop_token, shutdown_deadline.clone())
        .await
    {
        Some(result) => result?,
        None => {
            warn!(
                timeout_secs = shutdown_deadline.budget().drain().as_secs(),
                margin_secs = HTTP_FORCED_EXIT_MARGIN.as_secs(),
                "HTTP graceful shutdown exceeded its absolute deadline; terminating remaining connection tasks"
            );
        }
    }

    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum IngressColocationError {
    #[error("Storage and ingress must use the same database backend")]
    Backend,
    #[error("storage and ingress must share the same PostgreSQL database/schema: {identities:?}")]
    PostgresIdentity {
        identities: Box<waddle_xmpp::ClusterColocationIdentities>,
    },
    #[error("Storage and ingress must share one durable SQLite database")]
    SqliteDatabase,
    #[error(
        "cannot open an independent PostgreSQL child store from a physically attested pool; \
         use a supported shared-pool store handle"
    )]
    AttestedChildPoolUnsupported,
    #[error("a shared owner PostgreSQL pool cannot open an independent MAM child pool")]
    SharedOwnerChildPoolUnsupported,
    #[error(
        "an attested PostgreSQL inbox must inherit WADDLE_DATABASE_URL without an explicit inbox override"
    )]
    AttestedInboxRequiresInheritedGlobal,
    #[error(
        "an attested PostgreSQL {store} store must inherit WADDLE_DATABASE_URL without an explicit override"
    )]
    AttestedStoreRequiresInheritedGlobal { store: &'static str },
    #[error("clustered attested stream management requires live claim handles")]
    AttestedSmClaimsUnavailable,
    #[error("attested MAM storage must inherit WADDLE_DATABASE_URL without an explicit override")]
    AttestedMamRequiresInheritedGlobal,
    #[error("shared owner PostgreSQL {store} storage must inherit WADDLE_DATABASE_URL")]
    SharedOwnerRequiresInheritedGlobal { store: &'static str },
    #[error("attested MAM storage requires an independent operator owner/claim-schema handoff")]
    AttestedMamOwnerHandoffRequired,
    #[cfg(feature = "clustering")]
    #[error("clustered attested MAM storage requires live claim handles")]
    AttestedMamClaimsUnavailable,
    #[cfg(feature = "clustering")]
    #[error("clustered pending delivery requires live claim handles")]
    AttestedPendingClaimsUnavailable,
}

async fn ensure_postgres_ingress_colocation(
    store_identity: &PgIdentity,
    global: &Database,
) -> Result<()> {
    if global.driver() != DatabaseDriver::Postgres {
        return Err(IngressColocationError::Backend.into());
    }
    let global_identity = crate::db::lineage::live_postgres_identity(global).await?;
    if *store_identity != global_identity {
        return Err(IngressColocationError::PostgresIdentity {
            identities: Box::new(waddle_xmpp::ClusterColocationIdentities {
                store: store_identity.into(),
                global: (&global_identity).into(),
            }),
        }
        .into());
    }
    Ok(())
}

/// Open inbox reads on the database/schema used by ingress projection writes.
/// This startup invariant applies with or without clustering.
pub(crate) enum InboxStartup {
    /// The store shares the physically attested global handle, so its lineage
    /// must be registered as an alias of that exact boundary.
    AttachedGlobal(Arc<DatabaseInboxStorage>),
    /// The existing SQLite or ordinary PostgreSQL owner bootstrap path.
    OwnerInitialized(Arc<DatabaseInboxStorage>),
}

impl InboxStartup {
    pub(crate) fn storage(&self) -> &Arc<DatabaseInboxStorage> {
        match self {
            Self::AttachedGlobal(storage) | Self::OwnerInitialized(storage) => storage,
        }
    }
}

pub(crate) async fn create_ingress_inbox_storage(
    selection: &ResolvedXmppDatabaseUrl,
    global: &Database,
) -> Result<InboxStartup> {
    let database_url = selection.as_deref();
    let storage = match global.driver() {
        DatabaseDriver::Sqlite => {
            if database_url.is_some_and(|url| url != global.database_url()) {
                return Err(IngressColocationError::SqliteDatabase.into());
            }
            DatabaseInboxStorage::from_database(global.clone()).await?
        }
        DatabaseDriver::Postgres => {
            if global.uses_attested_postgres_pool() {
                // Only inherited selection identifies the already supplied
                // global handle. Never probe or open an explicit child URL.
                if !matches!(selection, ResolvedXmppDatabaseUrl::InheritedGlobal(_)) {
                    return Err(IngressColocationError::AttestedInboxRequiresInheritedGlobal.into());
                }
                let storage = DatabaseInboxStorage::attach_runtime_postgres(global.clone())
                    .await
                    .inspect_err(|_| {
                        waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                            waddle_xmpp::telemetry::attributes::RestrictedStore::Inbox,
                        )
                    })?;
                return Ok(InboxStartup::AttachedGlobal(Arc::new(storage)));
            }
            if global.ingress_pool_size().is_some() {
                if !matches!(selection, ResolvedXmppDatabaseUrl::InheritedGlobal(_)) {
                    return Err(IngressColocationError::SharedOwnerRequiresInheritedGlobal {
                        store: "inbox",
                    }
                    .into());
                }
                let storage = DatabaseInboxStorage::from_database(global.clone()).await?;
                return Ok(InboxStartup::OwnerInitialized(Arc::new(storage)));
            }
            let database_url = database_url.unwrap_or_else(|| global.database_url());
            // Opening inbox storage mutates its schema. Check the live identity
            // through a plain pool before initializing the configured database.
            let probe = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect(database_url)
                .await?;
            let identity = crate::db::lineage::live_postgres_identity_via_pg_pool(&probe).await;
            probe.close().await;
            ensure_postgres_ingress_colocation(&identity?, global).await?;
            let storage = DatabaseInboxStorage::open(Some(database_url)).await?;
            let database = storage.database();
            if database.driver() != DatabaseDriver::Postgres {
                return Err(IngressColocationError::Backend.into());
            }
            let identity = crate::db::lineage::live_postgres_identity(&database).await?;
            ensure_postgres_ingress_colocation(&identity, global).await?;
            storage
        }
    };
    Ok(InboxStartup::OwnerInitialized(Arc::new(storage)))
}

async fn ensure_mam_ingress_colocation(storage: &SqlxMamStorage, global: &Database) -> Result<()> {
    if let Some(pool) = storage.postgres_pool() {
        if global.driver() != DatabaseDriver::Postgres {
            return Err(IngressColocationError::Backend.into());
        }
        let mam_identity = crate::db::lineage::live_postgres_identity_via_pg_pool(pool).await?;
        ensure_postgres_ingress_colocation(&mam_identity, global).await?;
        return Ok(());
    }
    if global.driver() != DatabaseDriver::Sqlite {
        return Err(IngressColocationError::Backend.into());
    }
    let pool = storage
        .sqlite_pool()
        .ok_or(IngressColocationError::Backend)?;
    let (_, _, mam_file): (i64, String, String) = sqlx::query_as("PRAGMA database_list")
        .fetch_one(pool)
        .await?;
    let connection = global.guard().await?;
    let mut rows = connection.query("PRAGMA database_list", ()).await?;
    let global_file: String = rows
        .next()
        .await?
        .ok_or(IngressColocationError::SqliteDatabase)?
        .get(2)?;
    drop(rows);
    drop(connection);
    if mam_file.is_empty()
        || global_file.is_empty()
        || tokio::fs::canonicalize(mam_file).await? != tokio::fs::canonicalize(global_file).await?
    {
        return Err(IngressColocationError::SqliteDatabase.into());
    }
    Ok(())
}

/// Open MAM on the ingress database so archive writes participate in Phase B.
///
/// SQLite: MAM always lives in the global database (one pool, one file or one
/// in-memory database); a different `WADDLE_XMPP_MAM_DATABASE_URL` is a typed
/// configuration error. PostgreSQL: the configured URL must resolve to the
/// same live database/schema identity as the global database. Cluster
/// fencing is enabled only when the cluster has a live claim pair.
pub(crate) async fn create_websocket_mam_storage(
    database_url: Option<String>,
    clustering_enabled: bool,
    clustering_claim_pair_live: bool,
    global_db: &Database,
) -> Result<Arc<SqlxMamStorage>> {
    let storage = match global_db.driver() {
        DatabaseDriver::Sqlite => {
            if database_url
                .as_deref()
                .is_some_and(|url| url != global_db.database_url())
            {
                return Err(IngressColocationError::SqliteDatabase.into());
            }
            let pool = global_db
                .sqlite_pool()
                .ok_or(IngressColocationError::Backend)?;
            SqlxMamStorage::from_sqlite_pool(pool.clone()).await?
        }
        DatabaseDriver::Postgres => {
            if global_db.uses_attested_postgres_pool() {
                // `SqlxMamStorage::open` creates its own raw PgPool, so this
                // startup path cannot safely consume the physically attested
                // main/ingress pool yet.
                return Err(IngressColocationError::AttestedChildPoolUnsupported.into());
            }
            if global_db.ingress_pool_size().is_some() {
                return Err(IngressColocationError::SharedOwnerChildPoolUnsupported.into());
            }
            let database_url = database_url
                .as_deref()
                .unwrap_or_else(|| global_db.database_url());
            // Opening MAM mutates its schema. Prove colocation using a plain
            // connection before allowing those migrations to touch this URL.
            let probe = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect(database_url)
                .await?;
            let identity = crate::db::lineage::live_postgres_identity_via_pg_pool(&probe).await;
            probe.close().await;
            ensure_postgres_ingress_colocation(&identity?, global_db).await?;
            let opened = SqlxMamStorage::open(database_url).await.map_err(|error| {
                anyhow::anyhow!("Failed to initialize WebSocket MAM storage: {error}")
            })?;
            ensure_mam_ingress_colocation(&opened, global_db).await?;
            opened
        }
    };
    Ok(Arc::new(storage.with_cluster_fencing(
        clustering_enabled && clustering_claim_pair_live,
    )))
}

/// Selected MAM attachment for startup. The old legacy branch owns a child
/// pool; both shared branches retain the exact supplied main `Database`.
pub(crate) enum MamStartupStorage {
    Legacy(Arc<SqlxMamStorage>),
    Attested(Arc<DatabaseMamStorage>),
    OwnerShared(Arc<DatabaseMamStorage>),
}

impl MamStartupStorage {
    pub(crate) fn as_mam_storage(&self) -> Arc<dyn MamStorage> {
        match self {
            Self::Legacy(storage) => storage.clone(),
            Self::Attested(storage) | Self::OwnerShared(storage) => storage.clone(),
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn is_attested(&self) -> bool {
        matches!(self, Self::Attested(_))
    }

    pub(crate) fn lineage_alias_target(&self) -> Option<crate::db::lineage::DurableStore> {
        match self {
            Self::Legacy(_) => None,
            Self::Attested(_) | Self::OwnerShared(_) => {
                Some(crate::db::lineage::DurableStore::Global)
            }
        }
    }
}

/// Select MAM storage while retaining URL provenance through the attested
/// branch. Explicit overrides and ephemeral fallbacks are rejected before
/// any raw PostgreSQL probe or child-pool construction.
pub(crate) async fn select_websocket_mam_storage(
    selection: &ResolvedXmppDatabaseUrl,
    owner_handoff: Option<&MamOwnerClaimHandoff>,
    clustering_enabled: bool,
    clustering_claim_pair_live: bool,
    global_db: &Database,
) -> Result<MamStartupStorage> {
    if global_db.uses_attested_postgres_pool() {
        if !matches!(selection, ResolvedXmppDatabaseUrl::InheritedGlobal(_)) {
            return Err(IngressColocationError::AttestedMamRequiresInheritedGlobal.into());
        }
        let owner_handoff =
            owner_handoff.ok_or(IngressColocationError::AttestedMamOwnerHandoffRequired)?;
        // A clustered node fences archive writes with claims, so its claim
        // pair must be live. A node serving without clustering holds no
        // claims and attaches the archive alone.
        #[cfg(feature = "clustering")]
        if clustering_enabled && !clustering_claim_pair_live {
            return Err(IngressColocationError::AttestedMamClaimsUnavailable.into());
        }
        let storage = if clustering_enabled {
            DatabaseMamStorage::attach(
                global_db,
                owner_handoff.mam_owner.clone(),
                owner_handoff.claim_schema.clone(),
            )
            .await
        } else {
            DatabaseMamStorage::attach_single_node(
                global_db,
                owner_handoff.mam_owner.clone(),
                owner_handoff.claim_schema.clone(),
            )
            .await
        }
        .inspect_err(|_| {
            waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                waddle_xmpp::telemetry::attributes::RestrictedStore::Mam,
            )
        })?;
        return Ok(MamStartupStorage::Attested(Arc::new(storage)));
    }

    if global_db.ingress_pool_size().is_some() {
        if !matches!(selection, ResolvedXmppDatabaseUrl::InheritedGlobal(_)) {
            return Err(IngressColocationError::SharedOwnerRequiresInheritedGlobal {
                store: "MAM",
            }
            .into());
        }
        let storage = DatabaseMamStorage::attach_legacy_owner(
            global_db,
            clustering_enabled,
            clustering_claim_pair_live,
        )
        .await?;
        return Ok(MamStartupStorage::OwnerShared(Arc::new(storage)));
    }

    let storage = create_websocket_mam_storage(
        selection.clone_resolved_url(),
        clustering_enabled,
        clustering_claim_pair_live,
        global_db,
    )
    .await?;
    Ok(MamStartupStorage::Legacy(storage))
}

#[cfg(feature = "test-support")]
pub(crate) async fn select_mam_storage_for_test(
    selection: &ResolvedXmppDatabaseUrl,
    owner_handoff: Option<&MamOwnerClaimHandoff>,
    clustering_enabled: bool,
    clustering_claim_pair_live: bool,
    global_db: &Database,
) -> Result<(bool, Option<crate::db::lineage::DurableStore>)> {
    select_websocket_mam_storage(
        selection,
        owner_handoff,
        clustering_enabled,
        clustering_claim_pair_live,
        global_db,
    )
    .await
    .map(|storage| (storage.is_attested(), storage.lineage_alias_target()))
}

/// Explicit dependency bundle for [`create_router`]. Grouped into a
/// single struct so the signature stays under clippy's
/// `too_many_arguments` threshold as new deps are wired in (e.g. the
/// admin V2 plumbing PR additions to `AppState`).
pub(crate) struct RouterDeps {
    pub(crate) state: Arc<AppState>,
    pub(crate) server_config: ServerConfig,
    pub(crate) xmpp_config: XmppConfig,
    pub(crate) mam_storage: Arc<dyn MamStorage>,
    pub(crate) pubsub_database_storage: Arc<DatabasePubSubStorage>,
    pub(crate) owner_outbox: Option<NotificationOutboxStore>,
    pub(crate) acme_http01_challenge_service: Option<TowerHttp01ChallengeService>,
    pub(crate) shutdown_handle: waddle_ecdysis::ShutdownHandle,
    pub(crate) drain_complete: Arc<tokio::sync::Notify>,
    pub(crate) sm_drain_complete: tokio_util::sync::CancellationToken,
    pub(crate) connections_drained: Arc<std::sync::atomic::AtomicBool>,
    /// The one enclosing shutdown deadline (#2046 W1.10).
    pub(crate) shutdown_deadline: crate::shutdown_deadline::ShutdownDeadline,
    /// The S2S router, present exactly when S2S is enabled.
    pub(crate) s2s_router: Option<crate::s2s::route::S2sRouter>,
}

/// Create the Axum router with all routes and middleware.
pub(crate) async fn create_router(deps: RouterDeps) -> Result<Router> {
    let RouterDeps {
        state,
        server_config,
        xmpp_config,
        mam_storage,
        pubsub_database_storage,
        owner_outbox,
        acme_http01_challenge_service,
        shutdown_handle,
        drain_complete,
        sm_drain_complete,
        shutdown_deadline,
        connections_drained,
        s2s_router,
    } = deps;
    let shutdown_stop_token = shutdown_handle.stop_token();
    // Create auth broker state
    let auth_state = Arc::new(AuthState::new(
        state.clone(),
        &server_config,
        &xmpp_config.public_websocket_url,
        Some(server_config.session_key.as_bytes()),
    ));

    let websocket_state = create_websocket_state(
        Arc::clone(&state),
        &server_config,
        &xmpp_config,
        Arc::clone(&auth_state),
        WebSocketStorageDeps {
            mam_storage,
            pubsub_database_storage,
            owner_outbox,
            s2s_router: s2s_router.clone(),
        },
        shutdown_handle,
    )
    .await?;
    // The router delivers correlated responses and their errors to local
    // resources, and account traffic to local accounts, through the state
    // it is part of.
    if let Some(router) = &s2s_router {
        router.attach_local(Arc::new(
            crate::server::routes::websocket::s2s_delivery::WebSocketLocalDelivery::new(
                &websocket_state,
            ),
        ));
        // The same state hosts the rooms remote occupants use. Their seats
        // live in the global database, which every replica shares; a room's
        // stanza for a remote occupant leaves through the router, which
        // takes it only for a seat it holds; and decisions that name a
        // seated remote occupant read the evidence its seat was admitted
        // under.
        crate::server::routes::websocket::s2s_rooms::host_rooms(
            &websocket_state,
            router,
            state.db_pool.global().clone(),
        );
        // The same state serves its Spaces to remote principals: a Space is
        // reached only while its `federated` setting is on, and its event
        // notifications leave for the subscriptions remote accounts made
        // themselves.
        crate::server::routes::websocket::s2s_spaces::host_spaces(&websocket_state, router);
        // The notification outbox publishes to the Push Services of other
        // servers through the router, and the services' answers decide
        // whether their registrations stay enabled (XEP-0357 §5).
        crate::server::routes::websocket::s2s_push::host_remote_push(&websocket_state, router);
        // The account side enables traffic between remote senders and
        // local accounts in both directions (gate G18).
        router.attach_accounts(Arc::new(
            crate::server::routes::websocket::s2s_accounts::WebSocketLocalAccounts::new(
                &websocket_state,
            ),
        ));
    }

    // Install the OIDC → PEP profile bridge hook now that
    // `WebSocketState` (and its `pubsub_storage`) exists. The hook
    // captures cheap clones of the deps and runs the publish chain
    // in a `tokio::spawn` from `auth/callback.rs`.
    install_profile_publish_hook(&auth_state, websocket_state.clone());

    // One-shot OIDC-profile backfill at boot — best-effort,
    // bounded-concurrency, idempotent. Registered with
    // `profile_publish_tracker` so the graceful-shutdown drain
    // awaits it before tearing down. The auth callback path
    // continues to fire per-login, so a partial backfill is just
    // "we'll catch up next boot."
    //
    // The `shutdown_stop_token` is forwarded into the run so SIGTERM
    // short-circuits the row stream — without that, an N-row pass
    // could block the publish-tracker `wait()` in the graceful-
    // shutdown drain past the deployment grace period.
    let lineage_attested = websocket_state
        .deps
        .app_state
        .lineage_startup
        .get()
        .map(LineageReport::is_attested)
        .unwrap_or(false);
    if lineage_attested {
        let db_actor = websocket_state
            .deps
            .app_state
            .db_pool
            .global_actor()
            .clone();
        let backfill_state = websocket_state.clone();
        let backfill_cancel = shutdown_stop_token.clone();
        let span = tracing::info_span!("oidc_profile_backfill");
        let backfill_tracker = backfill_state.deps.protocol.profile_publish_tracker.clone();
        let _backfill_handle = backfill_tracker.spawn(async move {
            use tracing::Instrument;
            let db = match db_actor.ask(GetDatabase).await {
                Ok(db) => db,
                Err(error) => {
                    warn!(
                        error = %error,
                        "OIDC profile backfill: failed to acquire database; skipping run"
                    );
                    return;
                }
            };
            let deps = ProfilePublishDeps {
                state: backfill_state,
                vcard_store: VCardStore::new(db.into()),
                fetch_policy: FetchPolicy::default(),
            };
            let _report = async move {
                crate::profile::run_startup_backfill(&deps, backfill_cancel).await;
            }
            .instrument(span)
            .await;
        });
    } else {
        warn!("skipping OIDC profile backfill: lineage attestation failed");
    }

    spawn_critical_registry_supervisor(&websocket_state).await;
    // The startup attestation ran in `create_websocket_state`, before any
    // data-mutating bootstrap. A definitive failure latched the lifecycle
    // there (permanent, alive-unready; restart to recover); a transient-only
    // failure already failed startup outright, so reaching this point
    // unattested means the latched case.
    if lineage_attested {
        promote_to_serving_and_spawn_janitors(
            &websocket_state,
            server_config.clustering.orphan_reaper_interval,
        );
        super::space_deletion_delivery::spawn(
            Arc::clone(&websocket_state),
            s2s_router,
            shutdown_stop_token.clone(),
        );
    }
    spawn_graceful_shutdown_drain(
        Arc::clone(&websocket_state),
        shutdown_stop_token,
        Arc::clone(&drain_complete),
        sm_drain_complete,
        shutdown_deadline,
        connections_drained,
    );

    let extension_webhooks_router =
        routes::extension_webhooks::router(Arc::clone(&websocket_state));
    let livekit_webhook_router = routes::livekit_webhook::router(Arc::clone(&websocket_state))
        .await
        .map_err(|error| {
            anyhow::Error::new(error).context("failed to attach webhook delivery ledger")
        })?;
    let websocket_router = routes::websocket::router(websocket_state.clone());
    let calendar_feed_router =
        routes::calendar_feed::router(Arc::new(routes::calendar_feed::CalendarFeedState::new(
            Arc::clone(&auth_state),
            Arc::clone(&websocket_state.deps.protocol.pubsub_storage),
            server_config.session_key.as_bytes(),
        )));

    // Upload router for XEP-0363 HTTP File Upload
    let upload_state = Arc::new(UploadState::new(state.clone()));
    let upload_router = routes::uploads::router(upload_state);

    // Well-known endpoints for XMPP service discovery (XEP-0156)
    let well_known_router = routes::well_known::router(auth_state.clone());

    // `/health` reports runtime progress only; start its heartbeat before
    // the listener can serve the first liveness probe.
    spawn_runtime_progress_heartbeat(&state.runtime_progress);

    // Build the base router with operational health endpoints.
    let mut router = Router::new()
        .route("/health", get(health_handler))
        .route("/healthz", get(health_handler))
        .route("/ready", get(readiness_handler))
        .route("/readyz", get(readiness_handler))
        .route("/metrics", get(metrics_handler))
        .route("/api/v1/health", get(detailed_health_handler))
        .with_state(state);

    if let Some(challenge_service) = acme_http01_challenge_service {
        router = router.route_service(
            "/.well-known/acme-challenge/{challenge_token}",
            challenge_service,
        );
    }

    // Always merge auth surfaces. If no providers are configured these endpoints
    // return explicit errors.
    let auth_router = routes::auth::router(auth_state.clone());
    let device_router = routes::device::router(auth_state.clone());
    let xmpp_oauth_router = routes::xmpp_oauth::router(auth_state.clone());
    let auth_page_router = routes::auth_page::router(auth_state.clone());

    // Application routes live behind the same admission gate as WebSocket
    // upgrades: a node held out of `Serving` (failed/latched lineage
    // attestation, fencing, drain) must not accept HTTP requests that read
    // or mutate application state through a database it cannot vouch for.
    // Operational endpoints (health/readiness/metrics, ACME) stay ungated
    // on the base router above.
    let mut app_router = Router::new()
        .merge(auth_router)
        .merge(device_router)
        .merge(xmpp_oauth_router)
        .merge(auth_page_router)
        .merge(extension_webhooks_router)
        .merge(livekit_webhook_router)
        .merge(calendar_feed_router);

    // Test-only profile-publish route. Only mounted when:
    // 1. The fixed-account flag is on (the test harness opt-in).
    // 2. A non-empty `WADDLE_TEST_PROFILE_PUBLISH_TOKEN` is set.
    // Both must be true. Production deployments set neither, and even
    // a misconfigured staging that flips the flag without the token
    // does not mount the route.
    if let Some(auth) = build_test_profile_publish_auth(&auth_state.xmpp_domain) {
        app_router = app_router.merge(crate::server::profile_publish_route::router(
            websocket_state.clone(),
            auth,
        ));
    }

    // Debug state-inventory route. Mounted only when
    // `WADDLE_DEBUG_STATE_TOKEN` is set; production canary opts in by
    // setting the env var. Returns per-map `.len()` counts so a
    // Prometheus scrape can correlate the offending structure with
    // process RSS.
    if let Some(auth) = crate::server::state_inventory_route::debug_state_auth_from_env() {
        info!("Mounting /debug/state-inventory (WADDLE_DEBUG_STATE_TOKEN set)");
        app_router = app_router.merge(crate::server::state_inventory_route::router(
            websocket_state.clone(),
            auth,
        ));
    }

    let tenant_resolver = Arc::clone(&websocket_state.deps.app_state.tenant_resolver);
    // Always merge common routes required by XMPP, auth, upload, and operations.
    let app_router = app_router
        // Merge XMPP over WebSocket endpoint
        .merge(websocket_router)
        // Merge well-known endpoints for XMPP service discovery
        .merge(well_known_router)
        // Merge upload routes for XEP-0363 HTTP File Upload
        .merge(upload_router)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&tenant_resolver),
            crate::server::tenant_routing::resolve_tenant_host,
        ))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&websocket_state.deps.app_state),
            admission_gate,
        ));
    let router = router
        .merge(app_router)
        .layer(CompressionLayer::new())
        .layer(configure_cors(tenant_resolver))
        // These two observability layers stay outside CORS so preflight
        // responses are measured and receive the same span attributes as
        // requests that reach a route handler.
        .layer(middleware::from_fn(attach_http_route_template))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(make_request_span)
                .on_response(observe_http_response),
        );
    Ok(router)
}

/// Let the ingress authority admit rooms that enrolled host-grant scopes
/// manage, if this replica's runtime role holds exactly the grant store's
/// privileges and the store passes the restore fence for the replica's
/// configured restore epoch. The attachment binds the authority the fence
/// verified; an acceptance that reads another one is refused, and makes the
/// replica's gate verify the fence again in place.
///
/// The first check runs before the WebSocket state exists, so when it
/// passes no acceptance precedes it. A failure that a later attempt may pass
/// (a statement that failed, a bound that expired, SpiceDB that did not
/// answer, a fence refusal an operator can clear) is retried in the
/// background with a capped exponential backoff until the check passes,
/// finds that the role does not match the profile, or the replica stops. A
/// role that does not match the profile is checked again about every
/// [`REVERIFY_INTERVAL`](crate::permissions::host_grant::REVERIFY_INTERVAL),
/// so the owner phase's corrected grants attach the replica without a
/// restart. While the authority is unattached every acceptance for a
/// managed room is refused with a committed stanza error, and rooms that no
/// scope manages are unaffected, except the rooms of an enrollment only
/// SpiceDB holds. Once attached, the gate runs the fence again at the same
/// interval.
/// SQLite holds no canonical grant store and no enrolled scope, so there is
/// nothing to attach.
async fn attach_host_grant_store(
    ingress: &Arc<IngressAuthority>,
    state: &AppState,
    account_domain: waddle_xmpp::identity::CanonicalDomain,
    service_domains: &XmppServiceDomains,
    restore_epoch: crate::permissions::host_grant::RestoreEpoch,
    stop: tokio_util::sync::CancellationToken,
) {
    use crate::permissions::host_grant::{verification_retried, HostGrantStore};
    let Ok(store) = HostGrantStore::open(state.db_pool.global().clone()) else {
        return;
    };
    let gate = ingress.host_grant_gate();
    let _ = state.host_grant_gate.set(Arc::clone(&gate));
    // Every surface outside manifest acceptance decides managed rooms with
    // the attachment this gate holds, as the fence verifies, replaces and
    // drops it. When the surfaces' gate is already bound to another
    // attachment gate, they refuse every managed room; this gate is then
    // never verified either, so acceptance refuses them as well.
    if !state.host_grants.bind_attachment(Arc::clone(&gate)) {
        tracing::error!(
            kind = "attachment_gate_conflict",
            "The host-grant attachment gate was not bound: another one is bound already. Every \
             room an enrolled scope manages is refused on this replica"
        );
        return;
    }
    // The replica registers with the revocation fence once it holds an
    // attachment and a scope is enrolled, and decides nothing for a managed
    // room before that.
    if let Some(fence) = state.host_grants.fence() {
        fence.start();
    }
    let permissions = state.permission_actor.clone();
    // Admission, the initiator of a room administration request and
    // projection recovery's issuance all decide from one value: the served
    // account domain and the S2S snapshot this replica runs.
    let principals = state.grant_principals(account_domain);
    let issuance = service_domains.host_grant_issuance_policy(&principals);
    gate.install_verifier(
        store.clone(),
        permissions.clone(),
        principals,
        restore_epoch,
        stop.clone(),
    );
    // A failure is logged and counted by the gate.
    if let Err(error) = gate.verify_once().await {
        if verification_retried(&error) {
            gate.verify_in_background();
        }
    }
    gate.watch(crate::permissions::host_grant::REVERIFY_INTERVAL);
    match issuance {
        Some(issuance) => spawn_host_grant_recovery(gate, store, permissions, issuance, stop),
        None => warn!(
            kind = "issuance_policy",
            "Host-grant projection recovery was not started: a service domain is not canonical"
        ),
    }
}

/// How often recovery looks whether the replica's gate has attached.
const HOST_GRANT_RECOVERY_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Project and activate every recorded host-grant change whose projection
/// was not verified before, once this replica's gate first holds an
/// attachment (the restore fence passed): a change recorded by an
/// administration request whose reconciliation did not finish (a stopped
/// replica, an unreachable projection) becomes effective here, or stays
/// recorded and not effective, and a scope a declared restore closed is
/// reconstructed. Nothing is projected while the fence refuses the
/// authority. A reconstruction records lowered grants, deciding by
/// `issuance` what may be recorded for whom, so recovery runs under the
/// replica's issuance policy. Outcomes are logged by kind, without a scope
/// identifier.
fn spawn_host_grant_recovery(
    gate: Arc<crate::permissions::host_grant::HostGrantAttachmentGate>,
    store: crate::permissions::host_grant::HostGrantStore,
    permissions: kameo::actor::ActorRef<crate::permissions::PermissionActor>,
    issuance: crate::permissions::host_grant::IssuancePolicy,
    stop: tokio_util::sync::CancellationToken,
) {
    use crate::permissions::host_grant::{HostGrantAuthority, Reconciliation};
    tokio::spawn(async move {
        while !gate.verified() {
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(HOST_GRANT_RECOVERY_POLL) => {}
            }
        }
        let authority = HostGrantAuthority::new(store, permissions, issuance);
        match authority.recover_pending().await {
            Ok(outcomes) => {
                let unresolved = outcomes
                    .iter()
                    .filter(|(_, outcome)| {
                        !matches!(
                            outcome,
                            Ok(Reconciliation::Activated(_) | Reconciliation::AlreadyActive(_))
                        )
                    })
                    .count();
                info!(
                    scopes = outcomes.len(),
                    unresolved, "Host-grant projection recovery pass finished"
                );
            }
            Err(error) => {
                warn!(
                    kind = error.kind(),
                    "Host-grant projection recovery pass failed"
                );
            }
        }
    });
}

async fn open_ingress_authority(
    config: &ServerConfig,
    state: &AppState,
) -> Result<Arc<IngressAuthority>> {
    #[cfg(feature = "clustering")]
    let node_identity = if config.clustering.enabled {
        Some(
            state
                .clustering_claims
                .node_identity
                .clone()
                .ok_or(IngressStartupError::NodeIdentityMissing)?,
        )
    } else {
        None
    };
    let authority = create_ingress_authority(
        &config.ingress,
        &state.db_pool,
        &state.lineage_config,
        #[cfg(feature = "clustering")]
        node_identity,
    )
    .await?;
    authority.bind_receipt_fatal_fence(state.node_lifecycle.fatal_fence_token())?;
    Ok(Arc::new(authority))
}

async fn create_ingress_authority(
    config: &crate::config::IngressConfig,
    pool: &crate::db::DatabasePool,
    lineage: &crate::config::LineageConfig,
    #[cfg(feature = "clustering")] node_identity: Option<
        waddle_xmpp::ownership::SharedNodeIdentity,
    >,
) -> Result<IngressAuthority, crate::ingress::IngressStartupError> {
    if pool.global().uses_attested_postgres_pool() {
        return IngressAuthority::try_new_with_attested_database(
            config.clone(),
            pool.ingress(),
            lineage.clone(),
            #[cfg(feature = "clustering")]
            node_identity,
        )
        .await;
    }
    if pool.ingress().is_ingress_lane() {
        return IngressAuthority::try_new_with_owner_shared_database(
            config.clone(),
            pool.ingress(),
            lineage.clone(),
            #[cfg(feature = "clustering")]
            node_identity,
        )
        .await;
    }
    IngressAuthority::try_new(
        config.clone(),
        pool.global().clone(),
        lineage.clone(),
        #[cfg(feature = "clustering")]
        node_identity,
    )
    .await
}

#[cfg(feature = "test-support")]
pub(crate) async fn create_ingress_authority_for_test(
    config: &crate::config::IngressConfig,
    pool: &crate::db::DatabasePool,
    lineage: &crate::config::LineageConfig,
) -> Result<IngressAuthority, crate::ingress::IngressStartupError> {
    create_ingress_authority(
        config,
        pool,
        lineage,
        #[cfg(feature = "clustering")]
        None,
    )
    .await
}

struct WebSocketStorageDeps {
    mam_storage: Arc<dyn MamStorage>,
    pubsub_database_storage: Arc<DatabasePubSubStorage>,
    owner_outbox: Option<NotificationOutboxStore>,
    s2s_router: Option<crate::s2s::route::S2sRouter>,
}

async fn create_websocket_state(
    state: Arc<AppState>,
    server_config: &ServerConfig,
    xmpp_config: &XmppConfig,
    auth_state: Arc<AuthState>,
    storage: WebSocketStorageDeps,
    shutdown_handle: waddle_ecdysis::ShutdownHandle,
) -> Result<Arc<WebSocketState>> {
    let WebSocketStorageDeps {
        mam_storage,
        pubsub_database_storage,
        owner_outbox,
        s2s_router,
    } = storage;
    // Create connection registry for WebSocket message routing
    let connection_registry = Arc::new(ConnectionRegistry::new());
    // ADR-0017 Phase 3 Slice 6: complete the cross-node resume bridge
    // `clustering::start_if_enabled` handed the swarm's `RelayActor` empty
    // (the connection registry didn't exist yet at that point in startup) —
    // the same construction-order chicken-and-egg fix `local_claims` below
    // already applies. A no-op when clustering is disabled or this binary
    // lacks the `clustering` feature (`resume_bridge` is `None`).
    #[cfg(feature = "clustering")]
    if let Some(resume_bridge) = &state.clustering_claims.resume_bridge {
        resume_bridge.wire(Arc::clone(&connection_registry));
    }

    // ADR-0017 Phase 1: spawn the actor-backed per-user registry. It is
    // populated alongside `connection_registry` on the live register/
    // unregister path (dual-registration). It is now the authoritative routing
    // surface: bare-JID selection (`route_to_connection`, Slice 1) sources its
    // candidate set + RFC priority ranking from this actor (intersected with
    // DashMap liveness), and 1:1/DM/groupchat delivery (`deliver_*_to_full`,
    // Slice 2) routes through its `TrySend*` with no DashMap send fallback. The
    // empty-actor reaper (`spawn_user_actor_reaper`) prunes actors left empty by
    // delivery-path closed-channel eviction.
    let user_registry = {
        use kameo::actor::Spawn;
        waddle_xmpp::registry::UserRegistryActor::spawn(
            waddle_xmpp::registry::UserRegistryActor::new(),
        )
    };
    // ADR-0017 Phase 4 Slice 1b: wire the same clustering claim
    // store/identity pair into UserRegistry that SM sessions and rooms use.
    // A `None` pair (clustering disabled, non-Postgres, or non-clustering
    // build) leaves the registry on its single-node in-process default.
    // The single-node default is already observed: the registry constructs
    // its own ObservedClaimStore-wrapped InProcessClaimStore, so no
    // unconditional re-wiring is needed here (re-wiring after spawn races
    // hydration; #1648 review).
    if let Some((claim_store, node_identity)) = state.clustering_claims.claim_pair() {
        // An account's claim also covers coordinator bindings the registry
        // has no entry for, so the registry's release goes through the
        // coordinator. The coordinator is published before this node
        // serves a connection; until then the store is the cluster's own.
        let coordinator_state = Arc::downgrade(&state);
        let claim_store: Arc<dyn waddle_xmpp::ownership::ClaimStore> =
            Arc::new(crate::account_coordinator::MirrorClaimStore::new(
                claim_store,
                Arc::new(move || {
                    coordinator_state
                        .upgrade()
                        .and_then(|state| state.account_authority().coordinators().cloned())
                }),
            ));
        if let Err(_error) = user_registry
            .tell(waddle_xmpp::registry::WireUserClusteringClaims {
                claim_store,
                node_identity,
            })
            .mailbox_timeout(std::time::Duration::from_secs(2))
            .await
        {
            warn!("failed to wire clustering claims into the user registry");
        }
    }
    #[cfg(feature = "clustering")]
    if let Some(user_local_claims) = &state.clustering_claims.user_local_claims {
        user_local_claims.wire(user_registry.clone());
        user_local_claims.wire_connection_registry(Arc::clone(&connection_registry));
    }

    // Read the MUC room registry and PubSub storage off the shared
    // `AppState` — both are built in `start_with_config` so admin V2
    // handlers and the WebSocket transport operate on the same handles.
    let xmpp_domain = auth_state.xmpp_domain.clone();
    // Every bound account JID and served address is built from these domains,
    // so each must already be in the identity profile's canonical form.
    let account_domain = crate::auth::identity_profile::require_canonical_domains(
        &xmpp_domain,
        &[
            xmpp_config.muc_domain.as_str(),
            xmpp_config.spaces_jid.domain().as_str(),
        ],
    )
    .map_err(|error| {
        anyhow::anyhow!(
            "WADDLE_XMPP_DOMAIN, WADDLE_MUC_DOMAIN and WADDLE_SPACES_JID must be canonical domains \
             (lowercase, no trailing dot, A-labels): {error}"
        )
    })?;
    // #757: `muc`/`spaces` must match the registry/component domains the rest
    // of the server is built from, honoring `WADDLE_MUC_DOMAIN` /
    // `WADDLE_SPACES_JID`, rather than re-deriving `muc.<domain>`.
    let service_domains = XmppServiceDomains::new(
        &xmpp_domain,
        xmpp_config.muc_domain.as_str(),
        // `spaces` is consumed as a plain domain in disco routing
        // (`target_to == spaces_domain`); take the domain part so a
        // node-qualified `WADDLE_SPACES_JID` cannot break the comparison.
        xmpp_config.spaces_jid.domain().as_str(),
    );
    let room_registry = state.room_registry.clone();
    let pubsub_storage = Arc::clone(&state.pubsub_storage);

    let deferred_extension_host_tools = Arc::new(DeferredExtensionHostTools::default());
    let deferred_extension_inference_host = Arc::new(DeferredExtensionInferenceHost::default());
    // Each tenant runs its own extension runtime, built from the catalog
    // with one shared loader; its commands live in its own registry.
    let extensions = Arc::new(tenant_extensions(
        server_config,
        Arc::clone(&deferred_extension_host_tools),
        Arc::clone(&deferred_extension_inference_host),
        Arc::new(ServerExtensionCommands {
            pubsub_storage: Arc::clone(&pubsub_storage),
            app_state: Arc::clone(&state),
        }),
    )?);
    let default_extensions_service: jid::BareJid = service_domains.extensions.parse()?;
    let (_, extension_errors) = extensions
        .reconcile(&TenantExtensionsInput::all_from_resolver(
            &state.tenant_resolver,
            &default_extensions_service,
        ))
        .await;
    // The default tenant's configured extensions fail fast, as they did
    // before tenants had runtimes of their own; another tenant's failure
    // disables only its extensions.
    let default_tenant_id = state.tenant_resolver.fallback_tenant().tenant_id;
    if let Some(error) = extension_errors
        .into_iter()
        .find(|error| error.tenant_id == default_tenant_id)
    {
        return Err(anyhow::anyhow!(
            "failed to initialize configured extensions: {error}"
        ));
    }
    crate::server::extension_bot::install_bot_hats(
        &state.server_hats,
        service_domains.clone(),
        Arc::clone(&extensions),
        Arc::clone(&state.tenant_resolver),
    );
    let bot_avatars = Arc::new(BotAvatars::default());
    for runtime in extensions.runtimes() {
        bot_avatars.prefetch(runtime.manager());
    }

    let websocket_command_registry = Arc::new(waddle_xmpp::commands::CommandRegistry::new());

    let call_teardown_node_identity = state
        .clustering_claims
        .node_identity
        .clone()
        .unwrap_or_else(|| {
            waddle_xmpp::ownership::SharedNodeIdentity::new(
                waddle_xmpp::ownership::NodeIdentity::local(),
            )
        });
    let call_teardown_db = state.db_pool.global().clone();
    let call_teardown_outbox = Arc::new(
        if call_teardown_db.uses_attested_postgres_pool() {
            CallTeardownOutboxStore::attach_existing(call_teardown_db, call_teardown_node_identity)
                .await
                .inspect_err(|_| {
                    waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                        waddle_xmpp::telemetry::attributes::RestrictedStore::CallTeardown,
                    )
                })
        } else {
            CallTeardownOutboxStore::new_with_node_identity(
                call_teardown_db,
                call_teardown_node_identity,
            )
            .await
        }
        .map_err(|error| anyhow::anyhow!("failed to open call teardown outbox: {error}"))?,
    );
    let call_teardown_persistence = CallTeardownPersistenceSupervisor::new(
        Arc::clone(&call_teardown_outbox),
        tokio::runtime::Handle::current(),
    );
    // The restricted runtime role cannot run DDL: every store below attaches
    // to relations the migration owner prepared instead of creating them.
    let runtime_role = state.db_pool.global().uses_attested_postgres_pool();
    let room_effect_outbox = Arc::new(if runtime_role {
        RoomEffectOutboxStore::attach_serving(state.db_pool.global().clone())
            .await
            .inspect_err(|_| {
                waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                    waddle_xmpp::telemetry::attributes::RestrictedStore::RoomEffectOutbox,
                )
            })
            .map_err(|error| anyhow::anyhow!("failed to attach room effect outbox: {error}"))?
    } else {
        RoomEffectOutboxStore::try_new(state.db_pool.global().clone())
            .await
            .map_err(|error| anyhow::anyhow!("failed to initialize room effect outbox: {error}"))?
    });
    let room_effect_arm_supervisor = RoomEffectArmSupervisor::new(
        Arc::clone(&room_effect_outbox),
        tokio::runtime::Handle::current(),
    );
    // Build the sans-I/O stanza dispatcher with the handlers migrated so far.
    // See `waddle_xmpp::protocol` for the state-machine design; any IQ
    // namespace registered here short-circuits the legacy string-matching
    // path in `routes::websocket::handle_iq`.
    let mut stanza_dispatcher = waddle_xmpp::protocol::StanzaDispatcher::new();
    waddle_xmpp::protocol::handlers::register_default_handlers(&mut stanza_dispatcher);
    waddle_xmpp::protocol::handlers::register_default_message_handlers(&mut stanza_dispatcher);
    // Holds the `SfuService` after `register_call_handlers` so the
    // WebSocket layer can also call `unregister_call_participant`
    // when a session leaves a MUC (graceful unavailable or
    // disconnect/SM-expiry cleanup). Without this the SFU
    // participant lingers until LiveKit times them out — a stolen
    // JWT could replay in the meantime, and the channel UI keeps
    // showing the user as "in call" until the SFU notices on its
    // own.
    let mut sfu_service: Option<std::sync::Arc<dyn waddle_sfu::SfuService>> = None;
    // The async reconciliation view of the same concrete SFU, captured
    // here so a background task can poll LiveKit for ghosts once
    // `websocket_state` exists (see `spawn_reconciliation_task` below).
    let mut sfu_reconciler: Option<std::sync::Arc<dyn waddle_sfu::SfuReconciler>> = None;
    let mut call_teardown_executor: Option<waddle_sfu::LiveKitTeardownExecutor> = None;
    match waddle_sfu::SfuConfig::from_env() {
        Ok(Some(sfu_config)) => {
            let turn_tls_port = sfu_config.turn_tls_port;
            let turn_udp_port = sfu_config.turn_udp_port;
            match waddle_sfu::LiveKitSfu::new_with_observer(
                sfu_config,
                Arc::new(LiveKitAdminFailureObserver),
            ) {
                Ok(sfu_impl) => {
                    let sink_store = Arc::clone(&call_teardown_outbox);
                    let failure_sink: waddle_sfu::TeardownFailureSink = Arc::new(move |lite| {
                        let intent = CallTeardownIntent::from(lite);
                        let sink_store = Arc::clone(&sink_store);
                        Box::pin(async move {
                            let mut retry_delay = std::time::Duration::from_secs(5);
                            loop {
                                match sink_store.enqueue(intent.clone()).await {
                                    Ok(_) => break,
                                    Err(error) => {
                                        warn!(
                                            %error,
                                            retry_delay_ms = retry_delay.as_millis(),
                                            "failed to persist reported call teardown intent; retrying"
                                        );
                                        tokio::time::sleep(retry_delay).await;
                                        retry_delay = retry_delay
                                            .saturating_mul(2)
                                            .min(std::time::Duration::from_secs(10 * 60));
                                    }
                                }
                            }
                        })
                    });
                    let sfu_impl = sfu_impl.with_teardown_failure_sink(failure_sink);
                    call_teardown_executor = Some(sfu_impl.teardown_executor());
                    // Build the concrete SFU once, then hand out two
                    // trait-object views of it: the sync `SfuService`
                    // the XMPP handlers + WebSocket layer consume, and
                    // the async `SfuReconciler` the webhook route's
                    // background reconciliation task drives.
                    let sfu_concrete = std::sync::Arc::new(sfu_impl);
                    let sfu: std::sync::Arc<dyn waddle_sfu::SfuService> = sfu_concrete.clone();
                    let reconciler: std::sync::Arc<dyn waddle_sfu::SfuReconciler> = sfu_concrete;
                    waddle_xmpp::protocol::handlers::register_call_handlers(
                        &mut stanza_dispatcher,
                        Arc::clone(&sfu),
                        turn_tls_port,
                        turn_udp_port,
                    );
                    sfu_service = Some(sfu);
                    sfu_reconciler = Some(reconciler);
                    tracing::info!(
                        "LiveKit SFU configured; XEP-0166 Jingle + XEP-0215 extdisco handlers registered"
                    );
                }
                Err(error) => {
                    warn!(
                        %error,
                        "failed to build LiveKit SFU bridge; A/V calling will be unavailable"
                    );
                }
            }
        }
        Ok(None) => {
            tracing::info!(
                "LIVEKIT_* env vars unset; XMPP-native A/V calling disabled for this process"
            );
        }
        Err(error) => {
            warn!(%error, "invalid LiveKit configuration; A/V calling will be unavailable");
        }
    }
    let stanza_dispatcher = Arc::new(stanza_dispatcher);
    // Open pending delivery before SM recovery so poison-source quarantine can
    // settle durable ACK windows through the same store used by live delivery.
    // Both stores register their pools before the startup attestation gate.
    let pending_delivery_storage = create_pending_delivery_storage(
        xmpp_config,
        server_config,
        &state.clustering_claims,
        state.db_pool.global(),
        &state,
    )
    .await?;
    let sm_session_registry = create_sm_session_registry(
        xmpp_config,
        server_config,
        &state.clustering_claims,
        state.db_pool.global(),
        &state,
        Arc::clone(&pending_delivery_storage),
    )
    .await?;
    #[cfg(feature = "clustering")]
    if let Some(local_claims) = &state.clustering_claims.local_claims {
        local_claims.wire_connection_registry(Arc::clone(&connection_registry));
    }
    // ---- Startup lineage attestation gate (#1652) ----
    // All durable stores are open and registered; seal the registry and run
    // the one startup attestation pass BEFORE anything mutates application
    // data (XMPP topology bootstrap, VAPID provisioning, profile backfill,
    // LiveKit reconciliation). A mis-provisioned database must not be
    // written to by a node that will never serve from it. Transient
    // transport errors get a short bounded retry; a definitive failure
    // latches the lifecycle so no path (including clustering lease
    // recovery) can ever promote this process to `Serving` — recovery is an
    // operator restart after the cause is fixed.
    state.seal_lineage_registry();
    let lineage_report = attest_startup_lineage(&state).await;
    let lineage_attested = lineage_report.is_attested();
    if lineage_attested {
        info!("startup database lineage attestation passed");
    } else if lineage_report.is_transient_only() {
        // Unreachable database, nothing definitive: fail startup outright,
        // exactly like migrations against an unreachable database — the
        // orchestrator's restart backoff is the retry loop, and the next
        // boot runs the FULL bootstrap (topology, VAPID, backfill) instead
        // of promoting a half-bootstrapped node. Definitive refusals (the
        // `else` below) stay alive-unready instead, because restarting
        // cannot fix them and the readiness JSON is the diagnostic surface.
        for (store, status) in lineage_report.failures() {
            tracing::error!(
                store = %store,
                status = status.as_str(),
                "startup lineage attestation could not reach the database; exiting so the restart retries a full bootstrap"
            );
        }
        return Err(anyhow::anyhow!(
            "database unreachable during startup lineage attestation"
        ));
    } else {
        for (store, status) in lineage_report.failures() {
            tracing::error!(
                store = %store,
                status = status.as_str(),
                "database lineage attestation failed; node stays unready until the cause is fixed and the pod is restarted"
            );
        }
        let _ = state.lineage_latched.set(lineage_report.clone());
        state.node_lifecycle.latch_startup_block();
    }
    let _ = state.lineage_startup.set(lineage_report);
    // Admin V1 ad-hoc commands (`urn:waddle:admin:*`). Registered
    // alongside the extension commands so all `<command>` IQs route
    // through the same `CommandRegistry`. The admin commands rely on
    // [`crate::admin::is_community_owner`] for ACL; the registry has
    // no opinion on authorization, so refusing non-owners is the
    // handler's job.
    crate::admin::users_list::register(&websocket_command_registry, Arc::clone(&state)).await;
    // Admin V2 ad-hoc commands. The spaces handlers delegate to the
    // typed dependencies on `AppState` (`spaces_metadata_store`,
    // `pubsub_storage`, `room_registry`) wired up via #682/#683.
    crate::admin::spaces::register(&websocket_command_registry, Arc::clone(&state)).await;
    if lineage_attested {
        // Account lookups match canonical keys only, so every account row
        // needs its key before the node serves; the roster prune that
        // follows uses them.
        // Every tenant this process hosts is local: an account of any of
        // them stays a contact while it exists. Contacts at domains no
        // tenant serves are remote contacts and stay, with S2S enabled or
        // not (gate G18).
        let tenants = crate::server::routes::websocket::tenancy::hosted_tenants(
            &state,
            &xmpp_domain,
            &service_domains,
        );
        let hosted: Vec<crate::destination::ServedDomains> = tenants
            .iter()
            .filter_map(|tenant| tenant.served_domains().cloned())
            .collect();
        crate::auth::directory::reconcile_local_accounts(state.db_pool.global_actor(), &hosted)
            .await
            .map_err(|error| anyhow::anyhow!("failed to reconcile local accounts: {error}"))?;
        // Report, without identifiers, the accounts the identity profile
        // treats differently from before; nothing is changed. Each account
        // is read at its own tenant's domain.
        let account_domains: Vec<waddle_xmpp::identity::CanonicalDomain> =
            std::iter::once(account_domain.clone())
                .chain(tenants.iter().skip(1).filter_map(|tenant| {
                    waddle_xmpp::identity::CanonicalDomain::parse_canonical(tenant.domain()).ok()
                }))
                .collect();
        match crate::auth::identity_profile::reconcile_identity_profile(
            state.db_pool.global_actor(),
            &account_domains,
        )
        .await
        {
            Ok(report) => crate::auth::identity_profile::log_identity_profile_report(&report),
            Err(error) => warn!(%error, "identity profile reconciliation failed"),
        }
        // Each tenant's Spaces service holds its own bookmarks.
        for tenant in &tenants {
            let Ok(spaces_jid) = tenant.services().spaces.parse::<jid::BareJid>() else {
                continue;
            };
            match crate::auth::identity_profile::reconcile_bookmark_item_ids(
                &pubsub_database_storage.database(),
                &spaces_jid,
            )
            .await
            {
                Ok(report) => crate::auth::identity_profile::log_bookmark_item_report(&report),
                Err(error) => warn!(%error, "bookmark item id reconciliation failed"),
            }
        }
        // Catalog rows that name no tenant (written before the catalog was
        // tenant-scoped) are the default tenant's; they are assigned to it
        // before anything reads the catalog.
        let adopted = crate::server::xmpp_channels::adopt_unassigned_channels(
            state.db_pool.global_actor().clone(),
            &state.default_tenant_key(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        if adopted > 0 {
            info!(
                channels = adopted,
                "Assigned unscoped channel catalog rows to the default tenant"
            );
        }
        let default_membership =
            BootstrapMembershipConfig::from_env().serving(account_domain.as_str());
        if state.tenant_resolver.is_multi_tenant() {
            // Each tenant reconciles its own accounts in its own store; the
            // default tenant's are those of its account domain. The other
            // tenants are reconciled by their provisioning below.
            if let Err(error) = crate::server::bootstrap_membership::reconcile_tenant_accounts(
                state.db_pool.global_actor(),
                &state.permission_actor,
                state.default_tenant_key().tenant_id(),
                &default_membership,
            )
            .await
            {
                warn!(error = %error, "Failed to reconcile the default tenant's memberships");
            }
        } else {
            crate::server::bootstrap_membership::reconcile_existing_accounts_or_warn(
                state.db_pool.global_actor(),
                &state.permission_actor,
                &default_membership,
            )
            .await;
        }
        if let Err(error) = bootstrap_fresh_xmpp_topology(
            &state,
            Arc::clone(&pubsub_storage),
            &service_domains,
            &account_domain,
            &room_registry,
        )
        .await
        {
            warn!(error = %error, "Failed to bootstrap fresh XMPP topology");
        }
        // Grant reconciliation mutates application data and opens a lineage-
        // guarded transaction, after the rows that name no tenant were
        // assigned to the default tenant. Each tenant's grants follow its
        // runtime, now and whenever a tenants-directory reload changes it.
        crate::server::extension_commands::startup::start_tenant_extension_reconciliation(
            Arc::clone(&extensions),
            Arc::clone(&state),
            default_extensions_service.clone(),
            Arc::clone(&bot_avatars),
            shutdown_handle.stop_token(),
        )
        .await?;
        // Every other tenant gets its own topology and owners, now and
        // whenever a tenants-directory reload activates one.
        crate::server::topology::start_tenant_provisioning(
            Arc::clone(&state),
            Arc::clone(&pubsub_storage),
            room_registry.clone(),
            shutdown_handle.stop_token(),
        )
        .await;
    } else {
        warn!(
            "skipping membership reconciliation and XMPP topology bootstrap: lineage attestation failed"
        );
    }
    ensure_push_service_global_database_is_durable()?;
    // Under the restricted runtime role the owner phase has already prepared
    // every Push and notification store. Attach to them read-only; the owner
    // constructors below run DDL and provisioning the runtime role may not.
    let push_store: Arc<dyn waddle_xmpp::push::PushSubscriptionStore> = Arc::new(if runtime_role {
        DatabasePushRegistrationStore::attach_existing(state.db_pool.global().clone())
            .await
            .inspect_err(|_| {
                waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                    waddle_xmpp::telemetry::attributes::RestrictedStore::PushRegistrations,
                )
            })
            .map_err(|error| anyhow::anyhow!("failed to attach XEP-0357 storage: {error}"))?
    } else {
        DatabasePushRegistrationStore::try_new(state.db_pool.global().clone())
            .await
            .map_err(|error| anyhow::anyhow!("failed to initialize XEP-0357 storage: {error}"))?
    });
    // Provision (or load) the VAPID signing key once at boot. The
    // signer is `Arc<dyn VapidSigner>` so the publish-job worker can
    // sign once per (kid, aud, sub) and share the JWT across the device
    // fan-out. If provisioning, integrity checks, or commit acknowledgement
    // fail, no signer is returned and this startup fails.
    let vapid_signer = if runtime_role {
        VapidStorage::load_attested(
            state.db_pool.global().clone(),
            server_config.session_key.as_bytes(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("failed to load the prepared VAPID signer: {error}"))?
    } else if lineage_attested {
        VapidStorage::load_or_provision(
            state.db_pool.global().clone(),
            server_config.session_key.as_bytes(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("failed to load VAPID signer: {error}"))?
    } else {
        // This permanently unready node needs only a placeholder signer.
        // Creating it must not access the unattested database or environment.
        VapidStorage::generate_ephemeral_signer()
            .map_err(|error| anyhow::anyhow!("failed to create VAPID placeholder: {error}"))?
    };
    // Rate-limit outbound sends: global semaphore caps concurrent
    // requests at 64; per-(endpoint, urgency) leaky bucket spaces
    // same-pair sends to at least 100ms apart so one chatty relay+class
    // can't monopolize the global cap.
    let limiter = Arc::new(waddle_xmpp::push::limiter::Limiter::with_defaults());
    let raw_sender: Arc<dyn waddle_xmpp::push::WebPushSender> =
        Arc::new(waddle_xmpp::push::HttpWebPushSender::new());
    let web_push_sender: Arc<dyn waddle_xmpp::push::WebPushSender> = Arc::new(
        waddle_xmpp::push::limiter::RateLimitedWebPushSender::new(raw_sender, limiter),
    );
    // One Push Service store serves every active tenant's `push.<domain>`;
    // each account's nodes, registrations and notifications stay at its own
    // tenant's service. RFC 8292 §2: the VAPID key is shared, while each
    // delivery's `sub` claim is `mailto:postmaster@<recipient's tenant
    // domain>` (RFC 2142), so a relay reaches that tenant's operator.
    let push_services = crate::push_service::PushServices::of_tenants(
        Arc::clone(&state.tenant_resolver),
        crate::push_service::PushTenantIdentity::new(
            xmpp_domain.parse()?,
            service_domains.push.parse()?,
        ),
    );
    let push_service = if runtime_role {
        DatabasePushServiceStore::attach_existing(
            state.db_pool.global().clone(),
            server_config.session_key.as_bytes(),
            push_services.clone(),
            Arc::clone(&pubsub_storage),
        )
        .await
        .inspect_err(|_| {
            waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                waddle_xmpp::telemetry::attributes::RestrictedStore::PushService,
            )
        })
        .map_err(|error| anyhow::anyhow!("failed to attach XMPP Push Service: {error}"))?
    } else {
        DatabasePushServiceStore::new_with_secret_key_and_pubsub(
            state.db_pool.global().clone(),
            server_config.session_key.as_bytes(),
            push_services.clone(),
            Arc::clone(&pubsub_storage),
        )
        .await
        .map_err(|error| anyhow::anyhow!("failed to initialize XMPP Push Service: {error}"))?
    }
    .with_web_push_provider(vapid_signer, web_push_sender)
    .with_inbox_storage(Arc::clone(&state.inbox_storage));
    // APNs (#529): the `.p8` provider key is read once here. A
    // configured-but-unusable key fails boot rather than leaving Apple
    // devices silently undeliverable; no `WADDLE_APNS_*` at all leaves
    // APNs disabled (`apns-not-configured` attempts).
    let push_service = match server_config.apns.as_ref() {
        Some(apns_config) => {
            let tokens = apns_config
                .load_token_signer()
                .await
                .map_err(|error| anyhow::anyhow!("failed to load APNs provider key: {error}"))?;
            let sender = waddle_xmpp::push::apns::HttpApnsSender::try_new()
                .map_err(|error| anyhow::anyhow!("failed to build APNs sender: {error}"))?;
            info!(
                apns_topic = apns_config.topic.as_str(),
                "APNs delivery enabled for the XMPP Push Service"
            );
            push_service
                .with_apns_provider(
                    Arc::new(tokens),
                    Arc::new(sender),
                    apns_config.topic.clone(),
                )
                .map_err(|error| anyhow::anyhow!("invalid APNs VoIP topic: {error}"))?
        }
        None => {
            info!("APNs delivery disabled: WADDLE_APNS_* is not configured");
            push_service
        }
    };
    // FCM (#530): the service-account key is read and exercised once
    // here. A configured-but-unusable key fails boot rather than leaving
    // Android devices silently undeliverable; no `WADDLE_FCM_*` at all
    // leaves FCM disabled (`fcm-not-configured` attempts).
    let push_service = match server_config.fcm.as_ref() {
        Some(fcm_config) => {
            let tokens = fcm_config.load_token_source().await.map_err(|error| {
                anyhow::anyhow!("failed to load FCM service-account key: {error}")
            })?;
            let sender = waddle_xmpp::push::fcm::HttpFcmSender::try_new()
                .map_err(|error| anyhow::anyhow!("failed to build FCM sender: {error}"))?;
            info!(
                fcm_project_id = fcm_config.project_id.as_str(),
                fcm_app_id = fcm_config.app_id.as_str(),
                "FCM delivery enabled for the XMPP Push Service"
            );
            push_service.with_fcm_provider(
                Arc::new(tokens),
                Arc::new(sender),
                fcm_config.project_id.clone(),
                fcm_config.app_id.clone(),
            )
        }
        None => {
            info!("FCM delivery disabled: WADDLE_FCM_* is not configured");
            push_service
        }
    };
    let push_service = Arc::new(push_service);
    // XEP-0050 ad-hoc command handlers for `register-device` and
    // `disable-device` on `push.<domain>`. The command dispatcher
    // routes by node ([`CommandBoundary::PushService`]); registration
    // here is what makes the disco#items + dispatch arms wire up to
    // typed storage calls instead of returning service-unavailable.
    crate::push_service::commands::register(&websocket_command_registry, Arc::clone(&push_service))
        .await;
    crate::admin::push::register(
        &websocket_command_registry,
        Arc::clone(&state),
        Arc::clone(&push_service),
        xmpp_domain.parse()?,
    )
    .await;
    let notification_outbox = Arc::new(match owner_outbox {
        Some(outbox) => outbox,
        None if runtime_role => {
            NotificationOutboxStore::attach_existing(state.db_pool.global().clone())
                .await
                .inspect_err(|_| {
                    waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                        waddle_xmpp::telemetry::attributes::RestrictedStore::NotificationOutbox,
                    )
                })
                .map_err(|error| {
                    anyhow::anyhow!("failed to attach notification candidate outbox: {error}")
                })?
        }
        None => NotificationOutboxStore::try_new(state.db_pool.global().clone())
            .await
            .map_err(|error| {
                anyhow::anyhow!("failed to initialize notification candidate outbox: {error}")
            })?,
    });
    // Push initialization precedes outbox schema/adoption. Rebind only exact
    // accepted target tuples once canonical ancestry is available. Adoption
    // rewrites rows as part of schema preparation, so it belongs to the owner
    // phase and the runtime role only attaches to its result.
    if !runtime_role {
        push_service
            .adopt_notification_ancestry()
            .await
            .context("failed to adopt canonical notification ancestry")?;
    }
    let notification_settings_projection = Arc::new(NotificationSettingsProjectionStore::new(
        pubsub_database_storage.database(),
    ));
    let dnd_projection = Arc::new(DndProjectionStore::new(pubsub_database_storage.database()));
    let dnd_reader = Arc::new(PepDndReader::with_system_clock(Arc::clone(&dnd_projection)));
    let notification_activity = Arc::new(if runtime_role {
        NotificationActivityStore::attach_existing(state.db_pool.global().clone())
            .await
            .inspect_err(|_| {
                waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                    waddle_xmpp::telemetry::attributes::RestrictedStore::NotificationActivity,
                )
            })
            .map_err(|error| {
                anyhow::anyhow!("failed to attach notification activity projection: {error}")
            })?
    } else {
        NotificationActivityStore::try_new(state.db_pool.global().clone())
            .await
            .map_err(|error| {
                anyhow::anyhow!("failed to initialize notification activity projection: {error}")
            })?
    });

    let blocking_storage: Arc<dyn waddle_xmpp::xep::xep0191::BlockingStorage> =
        Arc::new(DatabaseBlockingStorage::new(state.db_pool.global().clone()));
    let caps_resolver = Arc::new(CapsResolver::default());

    let provider_ingress = Arc::new(
        ProviderIngressRegistry::from_env()
            .map_err(|error| anyhow::anyhow!("failed to load provider webhook config: {error}"))?,
    );
    let provider_dispatch_tasks = ProviderDispatchTracker::new();
    let ingress = open_ingress_authority(server_config, &state).await?;
    attach_host_grant_store(
        &ingress,
        &state,
        account_domain.clone(),
        &service_domains,
        server_config.host_grant_restore_epoch,
        shutdown_handle.stop_token(),
    )
    .await;
    let websocket_state = Arc::new(WebSocketState {
        #[cfg(feature = "test-support")]
        sasl2_test_capability: false,
        room_listings: Default::default(),
        muji_session_rooms: Default::default(),
        co_hosted_rooms: Default::default(),
        tenants: Default::default(),
        local_space_publications: Arc::new(tokio::sync::Semaphore::new(8)),
        deps: WebSocketDeps {
            app_state: state.clone(),
            auth_state: auth_state.clone(),
            default_services: service_domains,
            // With S2S enabled the router takes stanzas for remote
            // destinations; otherwise every one is refused with a local
            // stanza error.
            remote_route: match s2s_router {
                Some(router) => Arc::new(router),
                None => Arc::new(FederationDisabled),
            },
            protocol: ProtocolServices {
                connection_registry,
                user_registry,
                room_registry,
                mam_storage,
                inbox_storage: Arc::clone(&state.inbox_storage),
                threads_storage: Arc::new(InboxBackedThreadsStorage::new(
                    Arc::clone(&state.inbox_storage),
                )),
                blocking_storage,
                pending_delivery_storage,
                command_registry: websocket_command_registry,
                extensions,
                bot_avatars,
                dispatcher: stanza_dispatcher,
                muji_pre_dispatch_terminate_rate_limit: Arc::new(
                    waddle_xmpp::protocol::handlers::session_initiate_rate_limit::TerminateRateLimit::with_defaults(),
                ),
                muji_pre_dispatch_action_rate_limit: Arc::new(
                    waddle_xmpp::protocol::handlers::session_initiate_rate_limit::MujiActionRateLimit::with_defaults(),
                ),
                pubsub_storage,
                push_store,
                push_service,
                notification_outbox,
                call_teardown_outbox,
                call_teardown_persistence,
                room_effect_outbox,
                room_effect_arm_supervisor: room_effect_arm_supervisor.clone(),
                call_teardown_executor,
                notification_settings_projection,
                dnd_projection,
                dnd_reader,
                notification_activity,
                sm_session_registry,
                ingress,
                link_preview_resolves:
                    crate::server::routes::websocket::default_link_preview_resolve_permits(),
                caps_resolver,
                profile_locks: Arc::new(ProfileLockMap::new()),
                profile_publish_tracker: tokio_util::task::TaskTracker::new(),
                pep_feed_bridge: Arc::new(PepFeedBridge::new()),
                call_threads: Arc::new(dashmap::DashMap::new()),
                call_thread_end_locks: Arc::new(dashmap::DashMap::new()),
                extension_bot_rooms: Default::default(),
                remote_muc_memberships: Arc::new(
                    RemoteMucMemberships::default(),
                ),
                pending_local_muc_departures: Arc::new(
                    PendingLocalMucDepartures::default(),
                ),
                retired_accounts: Arc::default(),
                resolver_affiliation_syncs: Arc::new(
                    ResolverAffiliationSyncScheduler::default(),
                ),
                dm_call_threads: Arc::new(dashmap::DashMap::new()),
                dm_pin_store: Arc::new(DmPinStore::default()),
                dm_call_thread_projections: Arc::new(dashmap::DashSet::new()),
                pending_dm_call_offers: Arc::new(dashmap::DashMap::new()),
                sfu: sfu_service,
            },
            occupant_id_secret: server_config.occupant_id_secret.clone(),
            link_preview: server_config.link_preview.clone(),
            ws_keepalive: server_config.ws_keepalive,
            provider_ingress,
            provider_dispatch_tasks,
            inference_stream_tasks: tokio_util::task::TaskTracker::new(),
            shutdown: shutdown_handle,
        },
    });
    // The accounts of tenants this process hosts that federate with each
    // other reach each other's rooms through the state's room host.
    crate::server::routes::websocket::co_hosted_rooms::CoHostedRooms::attach(&websocket_state);
    // Admin commands notify the subscribers of what they take out of a
    // node through the state that serves those subscribers.
    websocket_state
        .deps
        .app_state
        .bind_notifications(&websocket_state);
    websocket_state
        .deps
        .protocol
        .ingress
        .bind_recovery_environment(Arc::downgrade(&websocket_state)
            as std::sync::Weak<dyn crate::ingress::RecoveryEnvironment>);
    websocket_state
        .deps
        .protocol
        .ingress
        .bind_occupant_id_secret(server_config.occupant_id_secret.clone());
    room_effect_arm_supervisor.attach_drain_state(&websocket_state);
    // The revocation fence drives this replica's sweep of the rooms it
    // hosts: a seated occupant the grants no longer admit is removed.
    crate::server::host_grant_revocation::install(&websocket_state);
    crate::admin::channels::register(
        &websocket_state.deps.protocol.command_registry,
        Arc::clone(&state),
        Arc::clone(&websocket_state),
        Arc::clone(&websocket_state.deps.protocol.connection_registry),
        Arc::clone(&websocket_state.deps.protocol.sm_session_registry),
        websocket_state.deps.protocol.sfu.clone(),
    )
    .await;
    #[cfg(feature = "clustering")]
    if let (Some(bridge), Some((claim_store, node_identity))) = (
        &state.clustering_claims.ordered_relay_delivery_bridge,
        state.clustering_claims.claim_pair(),
    ) {
        if let (Some(node_lease), Some(node_lease_ttl)) = (
            &state.clustering_claims.node_lease,
            state.clustering_claims.lease_ttl,
        ) {
            bridge.wire(Arc::new(OrderedRelayDeliveryServices {
                occupancy_database: state.db_pool.global().clone(),
                claim_store,
                allowlist_store: Arc::new(PostgresAllowlistStore::new(
                    state.db_pool.global().clone(),
                )),
                node_lease: Arc::clone(node_lease),
                node_lease_ttl,
                resource_presence: state.clustering_claims.resource_presence.clone(),
                cluster_membership: state.clustering_claims.cluster_membership.clone(),
                node_identity,
                connection_registry: Arc::clone(&websocket_state.deps.protocol.connection_registry),
                user_registry: websocket_state.deps.protocol.user_registry.clone(),
                sm_session_registry: Arc::clone(&websocket_state.deps.protocol.sm_session_registry),
                blocking_storage: Arc::clone(&websocket_state.deps.protocol.blocking_storage),
                web_socket_state: Arc::downgrade(&websocket_state),
            }));
            // The durable mailbox: this node's poller finds the entries it
            // owes a decision, and origin commits hint the owner through the
            // relay. Both idle while remote room acceptance uses the relay.
            websocket_state
                .deps
                .protocol
                .ingress
                .bind_mailbox_hints(Arc::clone(bridge) as Arc<_>);
            // Room actors record the seats they grant and remove through
            // the ingress authority, so a successor owner recovers them.
            if let Some(store) = state.clustering_claims.muc_durable_store.as_ref() {
                store.bind_occupancy_ledger(Arc::new(
                    crate::ingress::room_request::IngressOccupancyLedger::new(Arc::clone(
                        &websocket_state.deps.protocol.ingress,
                    )),
                ));
            }
            crate::clustering::route_bridge::spawn_mailbox_poller(Arc::clone(bridge));
        } else {
            warn!("ordered relay delivery bridge not wired: clustering node lease handle or TTL missing");
        }
    }
    deferred_extension_host_tools.set(Arc::new(extension_host_adapter::ExtensionHostAdapter::new(
        Arc::clone(&websocket_state),
    )));
    if let Some(broker_handles) =
        crate::server::extension_inference_host::build_startup_extension_inference_host(
            &websocket_state,
            &xmpp_domain,
            &server_config.broker,
        )
        .await?
    {
        state.set_broker_custody(broker_handles.custody);
        deferred_extension_inference_host.set(broker_handles.inference_host);
    }
    // Start the SFU ghost-reconciliation backstop: periodically ask
    // LiveKit who is actually connected and sweep registry entries (and
    // their MUC Muji presence) left behind by a lost
    // `participant_left`/`room_finished` webhook delivery. No-op when
    // A/V calling is unconfigured (`sfu_reconciler` is `None`).
    if let Some(reconciler) = sfu_reconciler {
        if lineage_attested {
            routes::livekit_webhook::spawn_reconciliation_task(
                Arc::clone(&websocket_state),
                reconciler,
            );
        } else {
            warn!("skipping LiveKit ghost reconciliation: lineage attestation failed");
        }
    }
    if lineage_attested {
        RoomObservationActors::start(&websocket_state, xmpp_config.designated_migrator.as_ref())
            .await?;
    } else {
        // Observer configuration and recovery write through lineage-guarded
        // transactions. Keep an unattested node alive for diagnostics without
        // initializing the observer store or enabling observation admission.
        warn!("skipping room observation startup: lineage attestation failed");
    }
    Ok(websocket_state)
}

/// Refuse application-route requests while this node is not admitting
/// clients — the same [`crate::clustering::NodeLifecycle`] gate WebSocket
/// upgrades use. Keeps a lineage-latched, fenced, or draining node from
/// reading or mutating application state over plain HTTP through a database
/// it cannot vouch for. Operational endpoints are mounted outside this gate.
async fn admission_gate(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    if let Err(error) = state.node_lifecycle.admit() {
        warn!(%error, path = %request.uri().path(), "refusing application request: node not admitting");
        use axum::response::IntoResponse as _;
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::response::Json(serde_json::json!({
                "status": "not_ready",
                "error": "node is not admitting application traffic",
            })),
        )
            .into_response();
    }
    next.run(request).await
}

/// Startup-only promotion plus the janitor fleet. Called exactly once per
/// process, when startup attestation passed. Returns without spawning
/// anything if a fence/drain/failure won the race to leave `Starting`.
fn promote_to_serving_and_spawn_janitors(
    websocket_state: &Arc<WebSocketState>,
    orphan_reaper_interval: std::time::Duration,
) {
    // Both critical registries have lifetime supervision before this runs.
    // Only after that fence is armed may a node still in `Starting`
    // transition to `Serving`. A lease fence/drain/failure that won during
    // slow startup remains authoritative until its own recovery path
    // explicitly serves.
    if let crate::clustering::StartupServingTransition::Blocked(admission) = websocket_state
        .deps
        .app_state
        .node_lifecycle
        .finish_startup()
    {
        // A fence/drain/failure won the race during slow startup: preserve
        // the non-serving state, but STILL start the janitor fleet. The
        // janitors are fence-aware (they run through runtime fences and
        // drains in steady state), and clustering's later lease-recovery
        // `serve()` re-admits clients without re-running this function — a
        // node recovered that way must not serve janitor-less forever.
        // Lineage attestation already passed (the only caller gates on it),
        // so the fail-closed no-janitors state applies solely to unattested
        // nodes.
        warn!(
            ?admission,
            "promotion attempted after node admission left Starting; preserving non-serving state"
        );
    }
    spawn_sm_expiry_janitor(websocket_state);
    crate::pubsub_item_expiry::spawn_pubsub_item_expiry_janitor(websocket_state);
    spawn_orphan_reaper_janitor(websocket_state, orphan_reaper_interval);
    spawn_pending_delivery_claim_janitor(websocket_state);
    spawn_notification_outbox_janitor(websocket_state);
    spawn_call_teardown_outbox_janitor(websocket_state);
    spawn_room_effect_outbox_janitor(websocket_state);
    spawn_push_service_publish_job_janitor(websocket_state);
    spawn_auth_state_janitor(websocket_state);
    // Ends the sessions of accounts the owner's command retired.
    crate::server::account_session_endings::spawn_account_session_endings(websocket_state);
    crate::auth::directory::spawn_account_key_backfill(
        websocket_state.deps.app_state.db_pool.global_actor(),
        ACCOUNT_KEY_BACKFILL_INTERVAL,
    );
    spawn_destroy_completion_janitor(websocket_state);
    spawn_room_dormancy_janitor(websocket_state);
    spawn_user_actor_reaper(websocket_state);
    #[cfg(feature = "clustering")]
    crate::server::session_janitors::spawn_remote_owner_mirror_janitor(websocket_state);
    crate::server::session_janitors::spawn_local_muc_departure_janitor(websocket_state);
    #[cfg(feature = "clustering")]
    crate::server::session_janitors::spawn_remote_muc_membership_reconciler(websocket_state);
    crate::server::state_inventory_metrics::spawn_state_inventory_publisher(websocket_state);
}

/// One startup attestation pass with a short bounded retry for transient
/// errors and an overall deadline. Definitive lineage failures do not retry.
async fn attest_startup_lineage(state: &AppState) -> LineageReport {
    const ATTEMPTS: u32 = 3;
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
    const OVERALL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
    // Bounds each boundary's probe so one stalled pool cannot withhold
    // another boundary's definitive answer for the whole deadline.
    const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

    let Some(registry) = state.lineage_registry.get() else {
        return LineageReport::initializing();
    };
    // Each completed pass lands in this slot so the overall deadline cannot
    // discard an already-returned DEFINITIVE report (one boundary answering
    // a mismatch while another stalls must latch, not fabricate a
    // transient-only timeout that exit-and-retries forever).
    let completed: std::sync::Mutex<Option<LineageReport>> = std::sync::Mutex::new(None);
    let pass = async {
        let mut last = registry
            .attest(
                &state.lineage_config,
                state.clustering_enabled,
                PROBE_TIMEOUT,
            )
            .await;
        if let Ok(mut slot) = completed.lock() {
            *slot = Some(last.clone());
        }
        for _ in 1..ATTEMPTS {
            if !last.is_transient_only() {
                break;
            }
            tokio::time::sleep(RETRY_DELAY).await;
            last = registry
                .attest(
                    &state.lineage_config,
                    state.clustering_enabled,
                    PROBE_TIMEOUT,
                )
                .await;
            if let Ok(mut slot) = completed.lock() {
                *slot = Some(last.clone());
            }
        }
        last
    };
    let report = match tokio::time::timeout(OVERALL_DEADLINE, pass).await {
        Ok(report) => report,
        Err(_) => completed
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .unwrap_or_else(LineageReport::timeout),
    };
    let unmatched = state.lineage_adopt_unmatched();
    if !unmatched.is_empty() {
        // Not a readiness failure: after a successful adoption (or a pod
        // restart with the one-shot action still rendered) the replayed
        // entries legitimately match nothing, while a restore that still
        // needs adoption keeps failing on its own identity mismatch. Loud
        // so an operator TYPO is still visible.
        for uuid in &unmatched {
            warn!(
                unmatched = %uuid,
                "lineage adopt entry matched no boundary; if this adoption already \
                 completed, remove WADDLE_DB_LINEAGE_ACTION — otherwise check the UUID"
            );
        }
    }
    report
}

/// Build the [`TestSeamAuth`] for the test profile-publish route, or
/// `None` if either the fixed-account flag or the per-process token is
/// not configured. The token is consumed from
/// `WADDLE_TEST_PROFILE_PUBLISH_TOKEN`; the JID allowlist is derived
/// from `WADDLE_TEST_FIXED_ACCOUNT_USERNAME` (default `admin`) plus
/// any `WADDLE_TEST_EXTRA_FIXED_ACCOUNTS` entries, all in the
/// configured XMPP domain.
fn build_test_profile_publish_auth(xmpp_domain: &str) -> Option<TestSeamAuth> {
    use crate::server::profile_publish_route::TestSeamAuth;

    if !crate::server::fixed_account::fixed_test_account_enabled() {
        return None;
    }

    let token = std::env::var("WADDLE_TEST_PROFILE_PUBLISH_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(token) = token else {
        warn!(
            "WADDLE_TEST_FIXED_ACCOUNT_ENABLED is set but WADDLE_TEST_PROFILE_PUBLISH_TOKEN is empty — \
             not mounting /api/test/profile-publish (set the token to enable wire-conformance tests)"
        );
        return None;
    };

    let mut localparts: Vec<String> = vec![std::env::var("WADDLE_TEST_FIXED_ACCOUNT_USERNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "admin".to_string())];
    if let Ok(extras) = std::env::var("WADDLE_TEST_EXTRA_FIXED_ACCOUNTS") {
        for entry in extras.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let username = entry
                .split_once(':')
                .map(|(u, _)| u)
                .unwrap_or(entry)
                .trim();
            if !username.is_empty() {
                localparts.push(username.to_string());
            }
        }
    }
    let allowed_jids: Vec<jid::BareJid> = localparts
        .into_iter()
        .filter_map(|lp| format!("{}@{}", lp, xmpp_domain).parse().ok())
        .collect();

    if allowed_jids.is_empty() {
        warn!(
            "WADDLE_TEST_PROFILE_PUBLISH_TOKEN is set but no valid fixed-account JID could be \
             parsed — not mounting /api/test/profile-publish"
        );
        return None;
    }

    Some(TestSeamAuth {
        token,
        allowed_jids,
    })
}

/// Build the OIDC → PEP profile-publish hook with cheap-clone deps
/// captured, and install it onto `auth_state`. The hook is invoked
/// from `auth/callback.rs` after every successful OIDC login (within
/// `tokio::spawn`, so login latency is unaffected).
fn install_profile_publish_hook(
    auth_state: &Arc<AuthState>,
    websocket_state: Arc<routes::websocket::WebSocketState>,
) {
    use crate::profile::{
        ensure_pep_profile_published, FetchPolicy, NameIntent, ProfilePublishDeps, ProfileSource,
    };

    let db_actor = websocket_state
        .deps
        .app_state
        .db_pool
        .global_actor()
        .clone();

    let tracker = websocket_state
        .deps
        .protocol
        .profile_publish_tracker
        .clone();
    let hook: super::routes::auth::ProfilePublishHook =
        std::sync::Arc::new(move |jid: jid::BareJid, source: ProfileSource| {
            // The sign-in just wrote `users.display_name`: stamp the new name
            // from the account's next stanza, not once the cached one ages.
            let ProfileSource::Oidc { name, .. } = &source;
            let display_names = &websocket_state.deps.app_state.account_display_names;
            match name {
                NameIntent::Set(name) => display_names.record(&jid, Some(name)),
                NameIntent::Remove => display_names.record(&jid, None),
                NameIntent::Skip => display_names.forget(&jid),
            }
            let websocket_state = Arc::clone(&websocket_state);
            let db_actor = db_actor.clone();
            // Carry the JID into the spawned task's tracing span so a
            // failure logged inside the future is correlated to the
            // user even after the closure capture is gone.
            let span = tracing::info_span!("oidc_profile_publish", jid = %jid);
            let fut = async move {
                let db = match db_actor.ask(GetDatabase).await {
                    Ok(db) => db,
                    Err(error) => {
                        warn!(
                            error = %error,
                            "OIDC profile publish: failed to acquire database; skipping"
                        );
                        return;
                    }
                };
                let deps = ProfilePublishDeps {
                    state: websocket_state,
                    vcard_store: VCardStore::new(db.into()),
                    fetch_policy: FetchPolicy::default(),
                };
                if let Err(error) = ensure_pep_profile_published(&deps, &jid, source).await {
                    warn!(error = %error, "OIDC profile publish chain failed (background)");
                }
            };
            use tracing::Instrument;
            // Register with the shutdown tracker so the
            // graceful-shutdown drain can `close().wait()` on
            // in-flight publishes before tearing down the runtime.
            // Closed trackers refuse new spawns; the auth callback
            // accepts that as "shutting down — skip this publish".
            // The `_handle` binding (rather than `_`) is intentional:
            // detaching the JoinHandle is exactly what we want here
            // (the tracker holds its own reference for `wait()`).
            let _handle = tracker.spawn(fut.instrument(span));
        });
    auth_state.install_profile_publish_hook(hook);
    tracing::debug!("OIDC → PEP profile-publish hook installed");
}

/// Maximum number of detached XEP-0198 sessions held resumable at
/// once (issue #1097 sizing item). Overflow evicts the oldest session
/// through the promote → confirm chain (no message loss), but each
/// eviction still costs its owner the resume window — size this above
/// the expected concurrent detached-session peak (roughly: peak
/// concurrent users × resume-window churn rate).
fn sm_max_sessions_from_env() -> usize {
    const MIN_SESSIONS: usize = 100;
    const MAX_SESSIONS: usize = 10_000_000;
    std::env::var("WADDLE_SM_MAX_SESSIONS")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .map(|v| v.clamp(MIN_SESSIONS, MAX_SESSIONS))
        .unwrap_or(waddle_xmpp::stream_management::DEFAULT_MAX_SESSIONS)
}

async fn create_sm_session_registry(
    xmpp_config: &XmppConfig,
    server_config: &ServerConfig,
    clustering: &ClusteringHandles,
    global_db: &Database,
    state: &Arc<AppState>,
    pending: Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>,
) -> Result<Arc<waddle_xmpp::stream_management::InMemorySmSessionRegistry>> {
    let sm_database_url = xmpp_config.sm_database_url.clone();
    if sm_database_url.is_ephemeral_fallback() {
        warn!(
            "Neither WADDLE_XMPP_SM_DATABASE_URL nor WADDLE_DATABASE_URL is set; \
             falling back to in-memory SQLite for SM session persistence. \
             Detached XEP-0198 sessions will NOT survive restart. Set one of \
             these env vars for durable session resumption (issue #209)."
        );
    }
    let sm_persistence = create_ingress_sm_storage(
        ingress_store_url(&sm_database_url, global_db, "SM")?,
        server_config.clustering.enabled,
        clustering,
        global_db,
    )
    .await?;
    state.register_lineage_alias(DurableStore::Sm, DurableStore::Global);
    // The durable session authority shares the ingress database with the
    // portable relations it writes.
    crate::sm_authority::check_durable_sm_mode_env()?;
    let durable_sm =
        crate::sm_authority::DurableSmSelection::open(global_db, server_config.clustering.enabled)
            .await?;
    if !durable_sm.store().is_clustered() {
        let store = durable_sm.store();
        // No binding of a previous process of this single node exists any
        // more, so the sessions it left owned are detached and resumable. A
        // clustered node proves owner loss per session by its claim instead.
        let detached = store
            .detach_owners_of_previous_process(chrono::Utc::now())
            .await?;
        if detached > 0 {
            info!(
                detached,
                "detached durable SM sessions owned by a previous process"
            );
        }
    }
    // The account coordinator is the only account-resource authority. Its
    // binding rows reference durable sessions, so it opens only together
    // with the durable session authority.
    crate::account_coordinator::warn_if_removed_selector_set();
    crate::config::warn_if_removed_remote_room_acceptance_set();
    let account_authority = crate::account_coordinator::AccountAuthoritySelection::open(
        global_db,
        clustering,
        server_config.clustering.enabled,
        true,
    )
    .await?;
    if !state.publish_durable_sm(durable_sm) {
        warn!("a stream-management authority was already selected; keeping the first selection");
    }
    if !state.publish_account_authority(account_authority) {
        warn!("an account-resource authority was already selected; keeping the first selection");
    }
    let mut sm_session_registry =
        waddle_xmpp::stream_management::InMemorySmSessionRegistry::with_capacity(
            sm_max_sessions_from_env(),
        )
        .with_persistence(Arc::clone(&sm_persistence))
        .with_pending_delivery_storage(pending);
    // ADR-0017 Phase 3 Slice 5: wire the SAME `ClaimStore`/live-identity
    // pair `clustering::start_if_enabled` constructed (never a second,
    // independent store) into the session registry's own claim
    // bookkeeping — without this, `claim_session` and reclaimed-claim settlement
    // silently stay on the single-node `InProcessClaimStore` default even
    // with clustering enabled and the fenced `SmPersistenceStorage` wired
    // in above. A `None` pair
    // (clustering disabled, non-Postgres, or a build without the
    // `clustering` feature) leaves today's single-node default untouched.
    // The registry's own single-node default is already an
    // ObservedClaimStore-wrapped InProcessClaimStore (#1648).
    if let Some((claim_store, node_identity)) = clustering.claim_pair() {
        sm_session_registry = sm_session_registry.with_claim_store(claim_store, node_identity);
    }
    // ADR-0017 Phase 3 Slice 6: wire the cross-node resume live-handshake
    // asker (over `RelayHandle`) alongside the claim store above — both are
    // `None`/absent under the exact same conditions (clustering disabled,
    // non-Postgres, or a build without the `clustering` feature), so the
    // cross-node resume fallback never has anything to ask in those cases
    // and single-node behavior stays byte-identical.
    #[cfg(feature = "clustering")]
    if let Some(stop_token) = &clustering.stop_token {
        let asker = SwarmRemoteResumeAsker::new(
            stop_token.clone(),
            server_config.clustering.messaging.mailbox_timeout,
            server_config.clustering.messaging.reply_timeout,
        );
        sm_session_registry = sm_session_registry.with_remote_resume_asker(Arc::new(asker));
    }
    let sm_session_registry = Arc::new(sm_session_registry);
    // Under the durable selector a detached session lives in the authority,
    // not in this registry's maps; its detached readers and appenders reach
    // those sessions through this attachment.
    if let Some(store) = state.durable_sm() {
        sm_session_registry.attach_durable_detached(Arc::new(
            crate::sm_authority::DurableDetachedRecipients::new(
                crate::sm_authority::DurableSmStore::clone(store),
            ),
        ));
    }
    // ADR-0017 Phase 3 Slice 5 (carried debt (b)): complete the
    // `LocallyClaimedEntities` `clustering::start_if_enabled` handed to
    // `self_fence::run_node_lease` empty — see
    // `clustering::local_claims::SmSessionLocalClaims`'s doc comment for
    // the full construction-order rationale. A no-op when clustering is
    // disabled or this binary lacks the `clustering` feature
    // (`clustering.local_claims` is `None`).
    #[cfg(feature = "clustering")]
    if let Some(local_claims) = &clustering.local_claims {
        local_claims.wire(Arc::clone(&sm_session_registry));
    }
    Ok(sm_session_registry)
}

/// Preserve whether the URL was inherited before passing an override to a
/// shared-pool store. An attested pool cannot safely reopen an explicit URL,
/// even when its text happens to match the global DSN.
fn ingress_store_url<'a>(
    selection: &'a ResolvedXmppDatabaseUrl,
    global: &Database,
    store: &'static str,
) -> Result<Option<&'a str>> {
    if global.uses_attested_postgres_pool() || global.ingress_pool_size().is_some() {
        return match selection {
            ResolvedXmppDatabaseUrl::InheritedGlobal(_) => Ok(None),
            ResolvedXmppDatabaseUrl::Explicit(_) | ResolvedXmppDatabaseUrl::EphemeralFallback => {
                if global.uses_attested_postgres_pool() {
                    Err(
                        IngressColocationError::AttestedStoreRequiresInheritedGlobal { store }
                            .into(),
                    )
                } else {
                    Err(IngressColocationError::SharedOwnerRequiresInheritedGlobal { store }.into())
                }
            }
        };
    }
    Ok(selection.as_deref())
}

#[cfg(feature = "test-support")]
pub(crate) async fn attach_sm_startup_for_test(
    selection: &ResolvedXmppDatabaseUrl,
    global: &Database,
    clustering_enabled: bool,
) -> Result<Arc<dyn waddle_xmpp::stream_management::persistence::SmPersistenceStorage>> {
    create_ingress_sm_storage(
        ingress_store_url(selection, global, "SM")?,
        clustering_enabled,
        &ClusteringHandles::default(),
        global,
    )
    .await
}

#[cfg(feature = "test-support")]
pub(crate) async fn attach_pending_startup_for_test(
    selection: &ResolvedXmppDatabaseUrl,
    global: &Database,
) -> Result<DatabasePendingDeliveryStorage> {
    create_ingress_pending_storage(
        ingress_store_url(selection, global, "pending delivery")?,
        global,
    )
    .await
}

/// Reject split stores before initializing schemas or hydrating retained sessions.
async fn ensure_ingress_storage_colocation(
    database_url: Option<&str>,
    global: &Database,
) -> Result<()> {
    match global.driver() {
        DatabaseDriver::Sqlite => {
            if database_url.is_some_and(|url| url != global.database_url()) {
                return Err(IngressColocationError::SqliteDatabase.into());
            }
        }
        DatabaseDriver::Postgres => {
            if global.uses_attested_postgres_pool() && database_url.is_some() {
                // Do not probe a separately configured URL with an ordinary
                // pool when the global database was opened with exact,
                // hook-bearing connection options. With no URL, the
                // downstream SM/pending store uses the same Database handle.
                return Err(IngressColocationError::AttestedChildPoolUnsupported.into());
            }
            if global.ingress_pool_size().is_some() && database_url.is_some() {
                return Err(IngressColocationError::SharedOwnerChildPoolUnsupported.into());
            }
            if let Some(database_url) = database_url {
                if !database_url.starts_with("postgres://")
                    && !database_url.starts_with("postgresql://")
                {
                    return Err(IngressColocationError::Backend.into());
                }
                let probe = sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect(database_url)
                    .await?;
                let identity = crate::db::lineage::live_postgres_identity_via_pg_pool(&probe).await;
                probe.close().await;
                ensure_postgres_ingress_colocation(&identity?, global).await?;
            }
        }
    }
    Ok(())
}

async fn create_ingress_sm_storage(
    database_url: Option<&str>,
    clustering_enabled: bool,
    clustering: &ClusteringHandles,
    global: &Database,
) -> Result<Arc<dyn waddle_xmpp::stream_management::persistence::SmPersistenceStorage>> {
    ensure_ingress_storage_colocation(database_url, global).await?;
    if global.uses_attested_postgres_pool() {
        // A clustered node fences every stream management write on its
        // claims, so it attaches the fenced store with the live claim pair
        // and the verified claim authority. Without them it must not fall
        // back to portable persistence, and it never runs an owner
        // initializer under the runtime credential.
        if clustering_enabled {
            #[cfg(feature = "clustering")]
            {
                let (claim_store, node_identity) = clustering
                    .claim_pair()
                    .ok_or(IngressColocationError::AttestedSmClaimsUnavailable)?;
                let authority = clustering
                    .claim_authority
                    .as_ref()
                    .ok_or(IngressColocationError::AttestedSmClaimsUnavailable)?;
                return Ok(Arc::new(
                    crate::sm_persistence_fenced::PostgresFencedSmPersistence::attach_runtime(
                        global.clone(),
                        claim_store,
                        node_identity,
                        authority,
                    )
                    .await
                    .inspect_err(|_| {
                        waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                            waddle_xmpp::telemetry::attributes::RestrictedStore::StreamManagement,
                        )
                    })?,
                ));
            }
            #[cfg(not(feature = "clustering"))]
            return Err(IngressColocationError::AttestedSmClaimsUnavailable.into());
        }
        return Ok(Arc::new(
            crate::sm_persistence::DatabaseSmPersistence::attach_runtime_postgres(global.clone())
                .await
                .inspect_err(|_| {
                    waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                        waddle_xmpp::telemetry::attributes::RestrictedStore::StreamManagement,
                    )
                })?,
        ));
    }
    Ok(crate::sm_persistence::open_for_cluster_mode_with_lineage(
        clustering_enabled,
        clustering.claim_pair(),
        global,
    )
    .await?)
}

/// Pending rows and ingress receipts must be written in the same database.
/// Validate configured locations before initializing any store-owned schema.
async fn create_ingress_pending_storage(
    database_url: Option<&str>,
    global: &Database,
) -> Result<DatabasePendingDeliveryStorage> {
    ensure_ingress_storage_colocation(database_url, global).await?;
    if global.uses_attested_postgres_pool() {
        return Ok(DatabasePendingDeliveryStorage::attach_runtime_postgres(
            global.clone(),
            waddle_xmpp::pending_delivery::QuotaPolicy::default_policy(),
        )
        .await
        .inspect_err(|_| {
            waddle_xmpp::telemetry::authority::record_restricted_attach_failure(
                waddle_xmpp::telemetry::attributes::RestrictedStore::PendingDelivery,
            )
        })?);
    }
    // Sharing the pool also preserves private in-memory SQLite identity.
    Ok(DatabasePendingDeliveryStorage::from_database(
        global.clone(),
        waddle_xmpp::pending_delivery::QuotaPolicy::default_policy(),
    )
    .await?)
}

async fn create_pending_delivery_storage(
    xmpp_config: &XmppConfig,
    server_config: &ServerConfig,
    clustering: &ClusteringHandles,
    global_db: &Database,
    state: &Arc<AppState>,
) -> Result<Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>> {
    let pending_delivery_url = xmpp_config.pending_delivery_database_url.clone();
    if pending_delivery_url.is_ephemeral_fallback() && global_db.is_in_memory_sqlite() {
        warn!(
            "Neither WADDLE_XMPP_PENDING_DELIVERY_DATABASE_URL nor \
             WADDLE_DATABASE_URL is set; falling back to in-memory SQLite. \
             Offline DMs queued via XEP-0160 will NOT survive restart. \
             Set WADDLE_DATABASE_URL to a SQLite path or Postgres URL \
             for durable offline delivery (issue #209)."
        );
    }
    let storage = create_ingress_pending_storage(
        ingress_store_url(&pending_delivery_url, global_db, "pending delivery")?,
        global_db,
    )
    .await?;
    #[cfg(feature = "clustering")]
    let storage =
        if server_config.clustering.enabled && global_db.driver() == DatabaseDriver::Postgres {
            if let Some((claim_store, node_identity)) = clustering.claim_pair() {
                storage.with_cluster_fencing(claim_store, node_identity)
            } else if global_db.uses_attested_postgres_pool() {
                return Err(IngressColocationError::AttestedPendingClaimsUnavailable.into());
            } else {
                warn!(
                "clustered pending delivery has no claim handles; using unfenced promotion inserts"
            );
                storage
            }
        } else {
            storage
        };
    #[cfg(not(feature = "clustering"))]
    let _ = (server_config, clustering);
    let database = storage.database();
    if database.uses_attested_postgres_pool() {
        // `create_ingress_pending_storage` attached the exact global handle;
        // re-running the owner lineage bootstrap here would perform runtime DDL.
        state.register_lineage_alias(DurableStore::PendingDelivery, DurableStore::Global);
    } else if database.is_in_memory_sqlite() {
        state.register_lineage_ephemeral(DurableStore::PendingDelivery);
    } else {
        crate::server::bootstrap_store_lineage(
            state,
            DurableStore::PendingDelivery,
            database.clone(),
        )
        .await?;
        state.register_lineage_database(DurableStore::PendingDelivery, database);
    }
    Ok(Arc::new(storage))
}

fn ensure_push_service_global_database_is_durable() -> Result<()> {
    if cfg!(test) {
        return Ok(());
    }
    let db_runtime = DatabaseRuntimeConfig::from_env()
        .map_err(|error| anyhow::anyhow!("failed to load database runtime config: {error}"))?;
    if push_service_database_is_restart_durable(&db_runtime) {
        return Ok(());
    }
    if env_flag("WADDLE_XMPP_PUSH_SERVICE_ALLOW_IN_MEMORY") {
        warn!(
            "WADDLE_XMPP_PUSH_SERVICE_ALLOW_IN_MEMORY is set; XEP-0357 Push Service \
             publish jobs are using in-memory SQLite and will NOT survive restart. \
             Use only in tests."
        );
        return Ok(());
    }
    anyhow::bail!(
        "XEP-0357 Push Service publish jobs require durable global storage. \
         Set WADDLE_DATABASE_URL to a durable SQLite/Postgres DSN, or set \
         WADDLE_XMPP_PUSH_SERVICE_ALLOW_IN_MEMORY=true only for tests."
    );
}

pub(crate) fn push_service_database_is_restart_durable(db_runtime: &DatabaseRuntimeConfig) -> bool {
    match db_runtime.driver {
        DatabaseDriver::Postgres => true,
        DatabaseDriver::Sqlite => !crate::db::sqlite_url_is_in_memory(&db_runtime.database_url),
    }
}

fn env_flag(key: &str) -> bool {
    std::env::var(key)
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod shutdown_bound_tests {
    use super::await_http_server_or_forced_exit;
    use crate::shutdown_deadline::{ShutdownBudget, ShutdownDeadline};

    fn drain_deadline(drain: std::time::Duration) -> ShutdownDeadline {
        ShutdownDeadline::new(ShutdownBudget::new(drain, std::time::Duration::ZERO))
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_connection_work_cannot_outlive_http_shutdown_deadline() {
        let stop = tokio_util::sync::CancellationToken::new();
        stop.cancel();

        let outcome = await_http_server_or_forced_exit(
            std::future::pending::<()>(),
            stop,
            drain_deadline(std::time::Duration::from_millis(10)),
        )
        .await;

        assert!(outcome.is_none());
    }

    #[tokio::test]
    async fn completed_http_server_wins_before_forced_exit() {
        let stop = tokio_util::sync::CancellationToken::new();
        let outcome = await_http_server_or_forced_exit(
            std::future::ready(7_u8),
            stop,
            drain_deadline(std::time::Duration::from_secs(30)),
        )
        .await;

        assert_eq!(outcome, Some(7));
    }
}

#[cfg(test)]
mod admin_failure_observer_tests {
    use super::LiveKitAdminFailureObserver;

    #[tokio::test]
    async fn observer_emits_admin_failure_counter() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        waddle_sfu::AdminCallObserver::admin_call_failed(
            &LiveKitAdminFailureObserver,
            waddle_sfu::AdminOp::ListRooms,
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.admin.call_failed", &[("op", "list_rooms")]),
            Some(1)
        );
    }
}

#[cfg(test)]
mod ingress_colocation_tests {
    use super::*;

    #[tokio::test]
    async fn readme_sqlite_launch_passes_ingress_colocation() {
        let readme = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md"));
        let directory = tempfile::tempdir().expect("temporary deployment volume");
        let configured = |name: &str| {
            let prefix = format!("-e {name}=");
            let value = readme
                .lines()
                .find_map(|line| line.trim().strip_prefix(&prefix))
                .expect("documented environment variable")
                .split_whitespace()
                .next()
                .expect("URL");
            value.replace("/var/lib/waddle", directory.path().to_str().expect("path"))
        };
        let global_url = configured("WADDLE_DATABASE_URL");
        let global = crate::db::Database::from_config(
            "readme",
            &crate::db::DatabaseConfig::new(crate::db::DatabaseDriver::Sqlite, &global_url),
        )
        .await
        .expect("global");
        create_websocket_mam_storage(
            Some(configured("WADDLE_XMPP_MAM_DATABASE_URL")),
            false,
            false,
            &global,
        )
        .await
        .expect("documented MAM boots");
        create_ingress_inbox_storage(
            &ResolvedXmppDatabaseUrl::Explicit(configured("WADDLE_XMPP_INBOX_DATABASE_URL")),
            &global,
        )
        .await
        .expect("documented inbox boots");
    }

    const LEGACY_MAM_OBJECTS: &[&str] = &[
        "ALTER TABLE mam_messages ADD COLUMN origin_dedup_sender_scope TEXT",
        "ALTER TABLE mam_messages ADD COLUMN origin_dedup_fingerprint TEXT",
        "CREATE UNIQUE INDEX idx_mam_origin_groupchat_sender_content_unique ON mam_messages(room_jid, origin_id, origin_dedup_sender_scope, origin_dedup_fingerprint) WHERE origin_id IS NOT NULL AND message_type = 'groupchat'",
        "CREATE UNIQUE INDEX idx_mam_origin_direct_content_unique ON mam_messages(room_jid, origin_id, origin_dedup_fingerprint) WHERE origin_id IS NOT NULL AND message_type <> 'groupchat'",
    ];

    #[tokio::test]
    async fn private_memory_router_fixture_shares_the_ingress_pool() {
        let global = crate::db::Database::in_memory("router-ingress")
            .await
            .expect("global");
        global
            .execute("CREATE TABLE shared_pool_marker (id INTEGER)")
            .await
            .expect("marker");
        let mam = create_websocket_mam_storage(None, false, false, &global)
            .await
            .expect("shared fixture MAM");
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'shared_pool_marker'",
        )
        .fetch_one(mam.sqlite_pool().expect("SQLite pool"))
        .await
        .expect("shared marker");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn sqlite_requires_the_same_durable_file_without_clustering() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let global = crate::db::Database::open_local(
            "ingress-colocation",
            directory.path().join("global.db"),
        )
        .await
        .expect("global database");
        let colocated = create_websocket_mam_storage(
            Some(global.database_url().to_owned()),
            false,
            false,
            &global,
        )
        .await;
        assert!(colocated.is_ok());
        let separate =
            crate::db::Database::open_local("separate-mam", directory.path().join("mam.db"))
                .await
                .expect("separate database");
        let split_mam = SqlxMamStorage::from_sqlite_pool(
            separate.sqlite_pool().expect("split SQLite pool").clone(),
        )
        .await
        .expect("seed split MAM schema");
        let split_pool = split_mam.sqlite_pool().expect("split SQLite pool");
        for statement in LEGACY_MAM_OBJECTS {
            sqlx::query(statement)
                .execute(split_pool)
                .await
                .expect("seed legacy MAM object");
        }
        let error = create_websocket_mam_storage(
            Some(separate.database_url().to_owned()),
            false,
            false,
            &global,
        )
        .await
        .err()
        .expect("reject separate file");
        assert!(error.downcast_ref::<IngressColocationError>().is_some());
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('mam_messages') WHERE name LIKE 'origin_dedup_%' ORDER BY name",
        )
        .fetch_all(split_pool)
        .await
        .expect("legacy columns survive rejection");
        assert_eq!(
            columns,
            ["origin_dedup_fingerprint", "origin_dedup_sender_scope"]
        );
        let indexes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN ('idx_mam_origin_groupchat_sender_content_unique', 'idx_mam_origin_direct_content_unique')",
        )
        .fetch_one(split_pool)
        .await
        .expect("legacy indexes survive rejection");
        assert_eq!(indexes, 2);
    }

    #[tokio::test]
    async fn postgres_requires_the_same_schema_without_clustering() {
        let Some(database_url) = waddle_ws_test_support::require_test_postgres_url() else {
            eprintln!("skipping postgres_requires_the_same_schema_without_clustering: WADDLE_TEST_POSTGRES_URL not set");
            return;
        };
        let admin = sqlx::PgPool::connect(&database_url)
            .await
            .expect("postgres admin");
        let global_schema = format!("ingress_colocation_{}", uuid::Uuid::new_v4().simple());
        let separate_schema = format!("mam_colocation_{}", uuid::Uuid::new_v4().simple());
        for schema in [&global_schema, &separate_schema] {
            sqlx::query(&format!("CREATE SCHEMA {schema}"))
                .execute(&admin)
                .await
                .expect("create schema");
        }
        let mut global_url = url::Url::parse(&database_url).expect("database URL");
        global_url
            .query_pairs_mut()
            .append_pair("options", &format!("-c search_path={global_schema}"));
        let mut separate_url = url::Url::parse(&database_url).expect("database URL");
        separate_url
            .query_pairs_mut()
            .append_pair("options", &format!("-c search_path={separate_schema}"));
        let config = crate::db::DatabaseConfig::new(
            crate::db::DatabaseDriver::Postgres,
            global_url.to_string(),
        );
        let global = crate::db::Database::from_config("ingress-colocation", &config)
            .await
            .expect("global");
        let shared =
            create_websocket_mam_storage(Some(global_url.to_string()), false, false, &global)
                .await
                .expect("colocated MAM");
        let split_mam = SqlxMamStorage::open(separate_url.as_str())
            .await
            .expect("seed split MAM schema");
        let split_pool = split_mam.postgres_pool().expect("split Postgres pool");
        for statement in LEGACY_MAM_OBJECTS {
            sqlx::query(statement)
                .execute(split_pool)
                .await
                .expect("seed legacy MAM object");
        }
        let error =
            create_websocket_mam_storage(Some(separate_url.to_string()), false, false, &global)
                .await
                .err()
                .expect("reject split MAM before schema initialization");
        assert!(matches!(
            error.downcast_ref::<IngressColocationError>(),
            Some(IngressColocationError::PostgresIdentity { .. })
        ));
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT column_name FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'mam_messages' AND column_name LIKE 'origin_dedup_%' ORDER BY column_name",
        )
        .fetch_all(split_pool)
        .await
        .expect("legacy columns survive rejection");
        assert_eq!(
            columns,
            ["origin_dedup_fingerprint", "origin_dedup_sender_scope"]
        );
        let indexes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_indexes WHERE schemaname = current_schema() AND indexname IN ('idx_mam_origin_groupchat_sender_content_unique', 'idx_mam_origin_direct_content_unique')",
        )
        .fetch_one(split_pool)
        .await
        .expect("legacy indexes survive rejection");
        assert_eq!(indexes, 2);
        split_pool.close().await;
        drop(shared);
        drop(global);
        for schema in [&global_schema, &separate_schema] {
            sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
                .execute(&admin)
                .await
                .expect("drop schema");
        }
    }

    #[tokio::test]
    async fn postgres_inbox_requires_the_same_schema_without_clustering() {
        let Some(database_url) = waddle_ws_test_support::require_test_postgres_url() else {
            eprintln!("skipping postgres_inbox_requires_the_same_schema_without_clustering: WADDLE_TEST_POSTGRES_URL not set");
            return;
        };
        let admin = sqlx::PgPool::connect(&database_url)
            .await
            .expect("postgres admin");
        let global_schema = format!("ingress_colocation_{}", uuid::Uuid::new_v4().simple());
        let separate_schema = format!("inbox_colocation_{}", uuid::Uuid::new_v4().simple());
        for schema in [&global_schema, &separate_schema] {
            sqlx::query(&format!("CREATE SCHEMA {schema}"))
                .execute(&admin)
                .await
                .expect("create schema");
        }
        let mut global_url = url::Url::parse(&database_url).expect("database URL");
        global_url
            .query_pairs_mut()
            .append_pair("options", &format!("-c search_path={global_schema}"));
        let mut separate_url = url::Url::parse(&database_url).expect("database URL");
        separate_url
            .query_pairs_mut()
            .append_pair("options", &format!("-c search_path={separate_schema}"));
        let config = crate::db::DatabaseConfig::new(
            crate::db::DatabaseDriver::Postgres,
            global_url.to_string(),
        );
        let global = crate::db::Database::from_config("ingress-colocation", &config)
            .await
            .expect("global");
        let shared = create_ingress_inbox_storage(
            &ResolvedXmppDatabaseUrl::Explicit(global_url.to_string()),
            &global,
        )
        .await
        .expect("colocated inbox");
        let error = create_ingress_inbox_storage(
            &ResolvedXmppDatabaseUrl::Explicit(separate_url.to_string()),
            &global,
        )
        .await
        .err()
        .expect("startup rejects split inbox schema without clustering");
        assert!(matches!(
            error.downcast_ref::<IngressColocationError>(),
            Some(IngressColocationError::PostgresIdentity { .. })
        ));
        let objects: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_class WHERE relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = $1)",
        )
        .bind(&separate_schema)
        .fetch_one(&admin)
        .await
        .expect("split inbox schema remains empty");
        assert_eq!(
            objects, 0,
            "rejected inbox URL must not create schema objects"
        );
        drop(shared);
        drop(global);
        for schema in [&global_schema, &separate_schema] {
            sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
                .execute(&admin)
                .await
                .expect("drop schema");
        }
    }

    #[tokio::test]
    async fn sqlite_inbox_requires_the_same_file_without_clustering() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let global =
            crate::db::Database::open_local("inbox-colocation", directory.path().join("global.db"))
                .await
                .expect("global");
        create_ingress_inbox_storage(
            &ResolvedXmppDatabaseUrl::Explicit(global.database_url().to_owned()),
            &global,
        )
        .await
        .expect("colocated inbox");
        let separate =
            crate::db::Database::open_local("separate-inbox", directory.path().join("inbox.db"))
                .await
                .expect("separate");
        let error = create_ingress_inbox_storage(
            &ResolvedXmppDatabaseUrl::Explicit(separate.database_url().to_owned()),
            &global,
        )
        .await
        .err()
        .expect("startup rejects split inbox database");
        assert!(matches!(
            error.downcast_ref::<IngressColocationError>(),
            Some(IngressColocationError::SqliteDatabase)
        ));
        let objects: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
            .fetch_one(separate.sqlite_pool().expect("split SQLite pool"))
            .await
            .expect("split inbox database remains empty");
        assert_eq!(
            objects, 0,
            "rejected inbox URL must not create schema objects"
        );
    }

    #[tokio::test]
    async fn sqlite_inbox_private_memory_shares_the_ingress_pool() {
        let global = crate::db::Database::in_memory("inbox-colocation")
            .await
            .expect("global");
        global
            .execute("CREATE TABLE shared_pool_marker (id INTEGER)")
            .await
            .expect("marker");
        let inbox =
            create_ingress_inbox_storage(&ResolvedXmppDatabaseUrl::EphemeralFallback, &global)
                .await
                .expect("shared inbox");
        inbox
            .storage()
            .database()
            .execute("INSERT INTO shared_pool_marker VALUES (1)")
            .await
            .expect("inbox uses the same private database");
    }

    #[tokio::test]
    async fn sqlite_rejects_private_memory_as_colocated() {
        let global = crate::db::Database::in_memory("ingress-colocation")
            .await
            .expect("global");
        let mam = SqlxMamStorage::open_in_memory().await.expect("MAM");
        assert!(ensure_mam_ingress_colocation(&mam, &global).await.is_err());
    }
}

#[cfg(test)]
#[path = "pending_colocation_tests.rs"]
mod pending_colocation_tests;

#[cfg(test)]
#[path = "sm_colocation_tests.rs"]
mod sm_colocation_tests;
