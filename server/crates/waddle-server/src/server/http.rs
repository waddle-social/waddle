use crate::auth::directory::ACCOUNT_KEY_BACKFILL_INTERVAL;
use crate::call_binding_runtime::CallBindingManagerError;
use crate::call_teardown_outbox::CallTeardownIntent;
use crate::call_teardown_outbox::CallTeardownOutboxStore;
use crate::call_teardown_outbox::CallTeardownPersistenceSupervisor;
use crate::config::ServerConfig;
use crate::db::blocking::DatabaseBlockingStorage;
use crate::db::lineage::DurableStore;
use crate::db::lineage::LineageReport;
use crate::db::Database;
use crate::destination::FederationDisabled;
use crate::dnd_projection::DndProjectionStore;
use crate::dnd_reader::PepDndReader;
#[cfg(any(test, feature = "test-support"))]
use crate::inbox::DatabaseInboxStorage;
use crate::ingress::IngressAuthority;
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
    spawn_graceful_shutdown_drain, spawn_notification_outbox_janitor,
    spawn_pending_delivery_claim_janitor, spawn_push_service_publish_job_janitor,
    spawn_room_dormancy_janitor, spawn_room_effect_outbox_janitor, spawn_sm_expiry_janitor,
    spawn_user_actor_reaper,
};
use crate::server::tenant_extensions::TenantExtensionsInput;
use crate::server::topology::bootstrap_fresh_xmpp_topology;
use crate::server::trace::{attach_http_route_template, make_request_span, observe_http_response};
use crate::server::AppState;
#[cfg(any(test, feature = "test-support"))]
use crate::server::ResolvedXmppDatabaseUrl;
use crate::server::XmppConfig;
use crate::threads::storage::InboxBackedThreadsStorage;
use anyhow::{Context, Result};
use axum::routing::get;
use axum::{middleware, Router};
use rustls_acme::tower::TowerHttp01ChallengeService;
use std::future::IntoFuture as _;
use std::sync::Arc;
use std::time::Duration;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};
use waddle_sfu::TeardownPersistenceOutcome;
use waddle_xmpp::mam::MamStorage;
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
pub(super) struct LiveKitAdminFailureObserver;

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

#[cfg(any(test, feature = "test-support"))]
/// Inbox reads share the database used by ingress projection writes.
pub(crate) struct InboxStartup {
    storage: Arc<DatabaseInboxStorage>,
}

#[cfg(any(test, feature = "test-support"))]
impl InboxStartup {
    pub(crate) fn storage(&self) -> &Arc<DatabaseInboxStorage> {
        &self.storage
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn create_ingress_inbox_storage(
    selection: &ResolvedXmppDatabaseUrl,
    global: &Database,
) -> Result<InboxStartup> {
    let database_url = selection.as_deref();
    if database_url.is_some_and(|url| url != global.database_url()) {
        return Err(IngressColocationError::SqliteDatabase.into());
    }
    let storage = DatabaseInboxStorage::from_database(global.clone()).await?;
    Ok(InboxStartup {
        storage: Arc::new(storage),
    })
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
        // reached as its access model allows, and its event notifications
        // leave for the subscriptions remote accounts made themselves.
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
        let backfill_state = websocket_state.clone();
        let backfill_cancel = shutdown_stop_token.clone();
        let span = tracing::info_span!("oidc_profile_backfill");
        let backfill_tracker = backfill_state.deps.protocol.profile_publish_tracker.clone();
        let _backfill_handle = backfill_tracker.spawn(async move {
            use tracing::Instrument;
            // Each account's rows are read and written on its own tenant's
            // database (`run_startup_backfill`, `ensure_pep_profile_published`).
            let deps = ProfilePublishDeps {
                state: backfill_state,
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
        promote_to_serving_and_spawn_janitors(&websocket_state);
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
    let livekit_webhook_router = routes::livekit_webhook::router(Arc::clone(&websocket_state));
    let websocket_router = routes::websocket::router(websocket_state.clone());
    let calendar_feed_router =
        routes::calendar_feed::router(Arc::new(routes::calendar_feed::CalendarFeedState::new(
            Arc::clone(&auth_state),
            state.clone(),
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

    // Test-only SQL observer route. It is compiled only with the
    // `test-support` feature, so a production binary has no such route; on
    // top of that it needs the fixed-account gate and its own non-empty
    // `WADDLE_TEST_SQL_TOKEN`.
    #[cfg(feature = "test-support")]
    if crate::server::fixed_account::fixed_test_account_enabled() {
        if let Some(token) = std::env::var("WADDLE_TEST_SQL_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            app_router = app_router.merge(crate::server::test_sql_route::router(
                websocket_state.clone(),
                crate::server::test_sql_route::TestSqlAuth { token },
            ));
        }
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
        .merge(upload_router);
    let app_router = compose_application_routes(
        app_router,
        livekit_webhook_router,
        Arc::clone(&websocket_state.deps.app_state),
    );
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

async fn open_ingress_authority(
    config: &ServerConfig,
    state: &AppState,
) -> Result<Arc<IngressAuthority>> {
    let authority =
        create_ingress_authority(&config.ingress, &state.db_pool, &state.lineage_config).await?;
    authority.bind_receipt_fatal_fence(state.node_lifecycle.fatal_fence_token())?;
    Ok(Arc::new(authority))
}

#[cfg(feature = "test-support")]
pub(crate) async fn create_ingress_authority_for_test(
    config: &crate::config::IngressConfig,
    pool: &crate::db::DatabasePool,
    lineage: &crate::config::LineageConfig,
) -> Result<IngressAuthority, crate::ingress::IngressStartupError> {
    create_ingress_authority(config, pool, lineage).await
}

struct WebSocketStorageDeps {
    mam_storage: Arc<dyn MamStorage>,
    pubsub_database_storage: Arc<DatabasePubSubStorage>,
    s2s_router: Option<crate::s2s::route::S2sRouter>,
}

/// Apply the production application routing and lifecycle middleware.
pub(crate) fn compose_application_routes(
    tenant_router: Router,
    livekit_webhook_router: Router,
    state: Arc<AppState>,
) -> Router {
    tenant_router
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state.tenant_resolver),
            crate::server::tenant_routing::resolve_tenant_host,
        ))
        // LiveKit is a deployment-scoped callback, not a tenant-hosted API.
        // The webhook handler authenticates the signed body and resolves its
        // tenant from the call binding/room. Both routers remain admission-gated.
        .merge(livekit_webhook_router)
        .layer(middleware::from_fn_with_state(state, admission_gate))
}

/// Refuse application-route requests while this node is not admitting
/// clients — the same [`crate::node_lifecycle::NodeLifecycle`] gate WebSocket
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
fn promote_to_serving_and_spawn_janitors(websocket_state: &Arc<WebSocketState>) {
    // Both critical registries have lifetime supervision before this runs.
    // Only after that fence is armed may a node still in `Starting`
    // transition to `Serving`. A lease fence/drain/failure that won during
    // slow startup remains authoritative until its own recovery path
    // explicitly serves.
    if let crate::node_lifecycle::StartupServingTransition::Blocked(admission) = websocket_state
        .deps
        .app_state
        .node_lifecycle
        .finish_startup()
    {
        // A fence/drain/failure won the race during slow startup: preserve
        // the non-serving state, but STILL start the janitor fleet. The
        // janitors are fence-aware (they run through runtime fences and
        // drains in steady state), so a later explicit `serve()` re-admits
        // clients without re-running this function. Lineage attestation already passed (the only caller gates on it),
        // so the fail-closed no-janitors state applies solely to unattested
        // nodes.
        warn!(
            ?admission,
            "promotion attempted after node admission left Starting; preserving non-serving state"
        );
    }
    spawn_sm_expiry_janitor(websocket_state);
    crate::pubsub_item_expiry::spawn_pubsub_item_expiry_janitor(websocket_state);
    spawn_pending_delivery_claim_janitor(websocket_state);
    spawn_notification_outbox_janitor(websocket_state);
    spawn_call_teardown_outbox_janitor(websocket_state);
    crate::server::audit_retention::spawn(websocket_state);
    spawn_room_effect_outbox_janitor(websocket_state);
    spawn_push_service_publish_job_janitor(websocket_state);
    spawn_auth_state_janitor(websocket_state);
    // Ends the sessions of accounts the owner's command retired.
    crate::server::account_session_endings::spawn_account_session_endings(websocket_state);
    crate::auth::directory::spawn_account_key_backfill(
        &websocket_state.deps.app_state,
        ACCOUNT_KEY_BACKFILL_INTERVAL,
    );
    spawn_destroy_completion_janitor(websocket_state);
    spawn_room_dormancy_janitor(websocket_state);
    spawn_user_actor_reaper(websocket_state);
    crate::server::session_janitors::spawn_local_muc_departure_janitor(websocket_state);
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
        let mut last = registry.attest(&state.lineage_config, PROBE_TIMEOUT).await;
        if let Ok(mut slot) = completed.lock() {
            *slot = Some(last.clone());
        }
        for _ in 1..ATTEMPTS {
            if !last.is_transient_only() {
                break;
            }
            tokio::time::sleep(RETRY_DELAY).await;
            last = registry.attest(&state.lineage_config, PROBE_TIMEOUT).await;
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
            // Carry the JID into the spawned task's tracing span so a
            // failure logged inside the future is correlated to the
            // user even after the closure capture is gone.
            let span = tracing::info_span!("oidc_profile_publish", jid = %jid);
            // The chain reads and writes the account's vcard-temp on its own
            // tenant's database (`ensure_pep_profile_published`).
            let fut = async move {
                let deps = ProfilePublishDeps {
                    state: websocket_state,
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
    global_db: &Database,
    state: &Arc<AppState>,
    pending: Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>,
    tenant_services: Option<&Arc<crate::server::tenant_services::TenantServices>>,
) -> Result<Arc<waddle_xmpp::stream_management::InMemorySmSessionRegistry>> {
    let sm_persistence: Arc<dyn waddle_xmpp::stream_management::persistence::SmPersistenceStorage> =
        match tenant_services {
            // The tenant boundary's lineage already covers this store.
            Some(services) => services.sm_persistence.clone(),
            None => {
                let sm_database_url = xmpp_config.sm_database_url.clone();
                if sm_database_url.is_ephemeral_fallback() {
                    warn!(
                        "Neither WADDLE_XMPP_SM_DATABASE_URL nor WADDLE_DATABASE_URL is set; \
                         falling back to in-memory SQLite for SM session persistence. \
                         Detached XEP-0198 sessions will NOT survive restart. Set one of \
                         these env vars for durable session resumption (issue #209)."
                    );
                }
                let persistence =
                    create_ingress_sm_storage(sm_database_url.as_deref(), global_db).await?;
                state.register_lineage_alias(DurableStore::Sm, DurableStore::Global);
                persistence
            }
        };
    // The durable session authority shares the ingress database with the
    // portable relations it writes.
    crate::sm_authority::check_durable_sm_mode_env()?;
    let durable_sm = crate::sm_authority::DurableSmSelection::open(global_db).await?;
    {
        let store = durable_sm.store();
        // No binding of a previous process of this single node exists any
        // more, so the sessions it left owned are detached and resumable.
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
    // Each account's bindings are on its tenant's database, beside the
    // durable sessions they reference; the default tenant's are here
    // (ADR-0022).
    let deployment_bindings =
        crate::account_bindings::DatabaseAccountBindingStore::open(global_db.clone()).await?;
    let account_authority =
        crate::account_coordinator::AccountAuthoritySelection::over_tenant_stores(
            Arc::new(crate::server::tenant_sm::TenantAccountBindings::new(
                state,
                deployment_bindings,
            )),
            true,
        )?;
    if !state.publish_durable_sm(durable_sm) {
        warn!("a stream-management authority was already selected; keeping the first selection");
    }
    if !state.publish_account_authority(account_authority) {
        warn!("an account-resource authority was already selected; keeping the first selection");
    }
    let sm_session_registry =
        waddle_xmpp::stream_management::InMemorySmSessionRegistry::with_capacity(
            sm_max_sessions_from_env(),
        )
        .with_persistence(Arc::clone(&sm_persistence))
        .with_pending_delivery_storage(pending);
    let sm_session_registry = Arc::new(sm_session_registry);
    // Under the durable selector a detached session lives in the authority,
    // not in this registry's maps; its detached readers and appenders reach
    // those sessions through this attachment, on the authority of each
    // account's tenant.
    if state.durable_sm().is_some() {
        sm_session_registry.attach_durable_detached(Arc::new(
            crate::server::tenant_sm::TenantDurableDetachedRecipients::new(state),
        ));
    }
    Ok(sm_session_registry)
}

#[cfg(feature = "test-support")]
pub(crate) async fn attach_sm_startup_for_test(
    selection: &ResolvedXmppDatabaseUrl,
    global: &Database,
) -> Result<Arc<dyn waddle_xmpp::stream_management::persistence::SmPersistenceStorage>> {
    create_ingress_sm_storage(selection.as_deref(), global).await
}

#[cfg(feature = "test-support")]
pub(crate) async fn attach_pending_startup_for_test(
    selection: &ResolvedXmppDatabaseUrl,
    global: &Database,
) -> Result<DatabasePendingDeliveryStorage> {
    create_ingress_pending_storage(selection.as_deref(), global).await
}

#[cfg(test)]
mod shutdown_bound_tests {
    use super::await_http_server_or_forced_exit;
    use crate::shutdown_deadline::{ShutdownBudget, ShutdownDeadline};

    fn drain_deadline(drain: std::time::Duration) -> ShutdownDeadline {
        ShutdownDeadline::new(ShutdownBudget::new(drain))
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
        let baseline_objects = separate.schema_object_count().await;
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
        let objects = separate.schema_object_count().await;
        assert_eq!(
            objects, baseline_objects,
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
}

#[cfg(test)]
#[path = "pending_colocation_tests.rs"]
mod pending_colocation_tests;

#[cfg(test)]
#[path = "sm_colocation_tests.rs"]
mod sm_colocation_tests;

async fn create_ingress_authority(
    config: &crate::config::IngressConfig,
    pool: &crate::db::DatabasePool,
    lineage: &crate::config::LineageConfig,
) -> Result<IngressAuthority, crate::ingress::IngressStartupError> {
    IngressAuthority::try_new(config.clone(), pool.global().clone(), lineage.clone()).await
}

async fn create_ingress_sm_storage(
    database_url: Option<&str>,
    global: &Database,
) -> Result<Arc<dyn waddle_xmpp::stream_management::persistence::SmPersistenceStorage>> {
    ensure_ingress_storage_colocation(database_url, global).await?;
    Ok(Arc::new(
        crate::sm_persistence::DatabaseSmPersistence::from_database(global.clone()).await?,
    ))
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
        s2s_router,
    } = storage;
    // Create connection registry for WebSocket message routing
    let connection_registry = Arc::new(ConnectionRegistry::new());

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

    // On a tenant database (production) the outbox and every other
    // ingress-side store come from the default tenant's own services; the
    // legacy shared-database stores below exist for the in-process test
    // harness, which runs on one SQLite database.
    let tenant_services = state.default_tenant_services();
    let call_teardown_outbox = match &tenant_services {
        Some(services) => Arc::clone(&services.call_teardown_outbox),
        None => {
            let call_teardown_node_identity = waddle_xmpp::ownership::SharedNodeIdentity::new(
                waddle_xmpp::ownership::NodeIdentity::local(),
            );
            Arc::new(
                CallTeardownOutboxStore::new_with_node_identity(
                    state.db_pool.global().clone(),
                    call_teardown_node_identity,
                )
                .await
                .map_err(|error| anyhow::anyhow!("failed to open call teardown outbox: {error}"))?,
            )
        }
    };
    let call_teardown_persistence = CallTeardownPersistenceSupervisor::new(
        Arc::clone(&call_teardown_outbox),
        tokio::runtime::Handle::current(),
    );
    let room_effect_outbox = match &tenant_services {
        Some(services) => Arc::clone(&services.room_effect_outbox),
        None => Arc::new(
            RoomEffectOutboxStore::try_new(state.db_pool.global().clone())
                .await
                .map_err(|error| {
                    anyhow::anyhow!("failed to initialize room effect outbox: {error}")
                })?,
        ),
    };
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
    let mut call_teardown_executor: Option<waddle_sfu::CallTeardownExecutors> = None;
    // In production, even delayed provider work belongs to the owning
    // tenant, not the default deployment outbox. Lightweight fixtures that
    // do not provision tenant-local databases retain their legacy sink.
    let durable_calls = tenant_services.is_some();
    let sink_persistence = call_teardown_persistence.clone();
    let weak_state = Arc::downgrade(&state);
    let failure_sink: waddle_sfu::TeardownFailureSink = Arc::new(move |lite| {
        let intent = CallTeardownIntent::from(lite);
        let sink_persistence = sink_persistence.clone();
        let weak_state = weak_state.clone();
        Box::pin(async move {
            if !durable_calls {
                return if sink_persistence.persist_batch(vec![intent]).await {
                    TeardownPersistenceOutcome::Persisted
                } else {
                    TeardownPersistenceOutcome::Abandoned
                };
            }
            if intent.binding_id.is_none() {
                warn!("refusing an unbound provider teardown in durable call mode");
                return TeardownPersistenceOutcome::Abandoned;
            }
            let mut retry_delay = Duration::from_secs(5);
            loop {
                // Do not keep the app alive while a tenant's storage is
                // unavailable. Resolve the current owner again when a
                // supervisor is detached or its persistence is cancelled.
                let supervisor = {
                    let Some(state) = weak_state.upgrade() else {
                        return TeardownPersistenceOutcome::Abandoned;
                    };
                    state
                        .call_binding_manager()
                        .map(|manager| manager.binding_persistence(&intent.call_id))
                };
                match supervisor {
                    Some(Ok(supervisor)) => {
                        // The reporter polls independent sink futures. A
                        // batch handoff alone does not acknowledge its receipt;
                        // wait for the supervisor's actual SQL commit.
                        if supervisor.persist_batch(vec![intent.clone()]).await {
                            return TeardownPersistenceOutcome::Persisted;
                        }
                    }
                    Some(Err(
                        CallBindingManagerError::UnknownOwner | CallBindingManagerError::Stopped,
                    )) => {
                        warn!("abandoning a reported teardown whose owning tenant is no longer served");
                        return TeardownPersistenceOutcome::Abandoned;
                    }
                    Some(Err(error)) => {
                        warn!(%error, "call teardown owning storage temporarily unavailable; retaining receipt");
                    }
                    None => {
                        warn!("call teardown binding manager unavailable; retaining receipt");
                    }
                }
                tokio::time::sleep(retry_delay).await;
                retry_delay = retry_delay.saturating_mul(2).min(Duration::from_secs(60));
            }
        })
    });
    state
        .tenant_resolver
        .bind_teardown_failure_sink(Arc::clone(&failure_sink));

    let mut turn_ports = (443, 3478);
    let current_shared = match waddle_sfu::SfuConfig::from_env() {
        Ok(Some(config)) => {
            turn_ports = (config.turn_tls_port, config.turn_udp_port);
            let descriptor = crate::call_binding::ProviderDescriptor::shared(
                config.ws_url.clone(),
                &config.api_key,
            );
            match descriptor {
                Ok(descriptor) => match waddle_sfu::LiveKitSfu::new_with_observer(
                    config,
                    Arc::new(LiveKitAdminFailureObserver),
                ) {
                    Ok(sfu) => Some((
                        descriptor,
                        Arc::new(waddle_sfu::TenantSfu::new(Arc::new(
                            sfu.with_teardown_failure_sink(Arc::clone(&failure_sink)),
                        ))),
                    )),
                    Err(error) => {
                        warn!(%error, "failed to build current shared LiveKit SFU");
                        None
                    }
                },
                Err(error) => {
                    warn!(%error, "invalid shared LiveKit provider descriptor; new shared calls disabled");
                    None
                }
            }
        }
        Ok(None) => None,
        Err(error) => {
            warn!(%error, "invalid LiveKit configuration; new shared calls disabled");
            None
        }
    };
    // A retained shared handle can keep old calls recoverable after the
    // current shared configuration is removed. It is never an accepting
    // provider. Dedicated-only discovery without any shared anchor is #3300.
    let retained_shared = if durable_calls {
        Some(crate::call_binding_runtime::RetainedSharedSfus::from_env(
            &state.tenant_resolver,
        )?)
    } else {
        None
    };
    let anchor = current_shared
        .as_ref()
        .map(|(_, handle)| Arc::clone(handle))
        .or_else(|| {
            retained_shared
                .as_ref()
                .and_then(crate::call_binding_runtime::RetainedSharedSfus::anchor)
        });
    if let Some(anchor) = anchor {
        let router = Arc::new(waddle_sfu::SfuRouter::new(
            (*anchor).clone(),
            Arc::clone(&state.tenant_resolver) as Arc<dyn waddle_sfu::DedicatedSfus>,
        ));
        if let Some(retained) = retained_shared {
            let manager = Arc::new(crate::call_binding_runtime::CallBindingManager::new(
                &state,
                Arc::clone(&router),
                current_shared,
                retained,
                crate::call_binding_runtime::drain_max_from_env()?,
            )?);
            // Manager construction enables strict mode before any route or
            // handler is exposed. Initial durable writes/recovery follow
            // startup lineage attestation below.
            state.install_call_binding_manager(manager)?;
        }
        call_teardown_executor = Some(router.teardown_executors());
        let sfu: Arc<dyn waddle_sfu::SfuService> = router.clone();
        let reconciler: Arc<dyn waddle_sfu::SfuReconciler> = router;
        waddle_xmpp::protocol::handlers::register_call_handlers(
            &mut stanza_dispatcher,
            Arc::clone(&sfu),
            turn_ports.0,
            turn_ports.1,
        );
        sfu_service = Some(sfu);
        sfu_reconciler = Some(reconciler);
        tracing::info!("LiveKit call handlers registered");
    } else {
        tracing::info!("No current or retained shared SFU anchor; XMPP call service disabled");
    }
    let stanza_dispatcher = Arc::new(stanza_dispatcher);
    // Open pending delivery before SM recovery so poison-source quarantine can
    // settle durable ACK windows through the same store used by live delivery.
    // Both stores register their pools before the startup attestation gate.
    let pending_delivery_storage: Arc<
        dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage,
    > = match &tenant_services {
        Some(services) => services.pending_delivery_storage.clone(),
        None => {
            create_pending_delivery_storage(xmpp_config, state.db_pool.global(), &state).await?
        }
    };
    let sm_session_registry = create_sm_session_registry(
        xmpp_config,
        state.db_pool.global(),
        &state,
        Arc::clone(&pending_delivery_storage),
        tenant_services.as_ref(),
    )
    .await?;
    // ---- Startup lineage attestation gate (#1652) ----
    // All durable stores are open and registered; seal the registry and run
    // the one startup attestation pass BEFORE anything mutates application
    // data (XMPP topology bootstrap, VAPID provisioning, profile backfill,
    // LiveKit reconciliation). A mis-provisioned database must not be
    // written to by a node that will never serve from it. Transient
    // transport errors get a short bounded retry; a definitive failure
    // latches the lifecycle so no path can ever promote this process to
    // `Serving` — recovery is an operator restart after the cause is fixed.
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
    if lineage_attested {
        if let Some(manager) = state.call_binding_manager() {
            // Restore retained providers and every live binding before the
            // server can publish the call service and admit signaling.
            if let Err(error) = manager.refresh().await {
                // Strict routing refuses an unresolved owner rather than
                // falling back to the default tenant. One unavailable
                // tenant database must not stop unrelated tenants.
                warn!(%error, "some tenant call bindings could not be restored; affected calls fail closed until recovery");
            }
        }
    }
    // Admin V1 ad-hoc commands (`urn:waddle:admin:*`). Registered
    // alongside the extension commands so all `<command>` IQs route
    // through the same `CommandRegistry`. The admin commands rely on
    // [`crate::admin::is_community_owner`] for ACL; the registry has
    // no opinion on authorization, so refusing non-owners is the
    // handler's job.
    crate::admin::users_list::register(&websocket_command_registry, Arc::clone(&state)).await;
    // XEP-0133 Delete User: the way an account is retired.
    crate::admin::delete_user::register(&websocket_command_registry, Arc::clone(&state)).await;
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
        // Each served tenant's accounts are on its own database (ADR-0022).
        // A tenant opened after startup gets the periodic key pass
        // (`spawn_account_key_backfill`), not this one.
        for (tenant_id, db) in state.served_account_dbs() {
            crate::auth::directory::reconcile_local_accounts(db.global_actor(), &hosted)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "failed to reconcile local accounts of tenant '{tenant_id}': {error}"
                    )
                })?;
        }
        // Report, without identifiers, the accounts the identity profile
        // treats differently from before; nothing is changed. Each account
        // is read at its own tenant's domain.
        let account_domains: Vec<waddle_xmpp::identity::CanonicalDomain> =
            std::iter::once(account_domain.clone())
                .chain(tenants.iter().skip(1).filter_map(|tenant| {
                    waddle_xmpp::identity::CanonicalDomain::parse_canonical(tenant.domain()).ok()
                }))
                .collect();
        for (tenant_id, db) in state.served_account_dbs() {
            match crate::auth::identity_profile::reconcile_identity_profile(
                db.global_actor(),
                &account_domains,
            )
            .await
            {
                Ok(report) => crate::auth::identity_profile::log_identity_profile_report(&report),
                Err(error) => {
                    warn!(%tenant_id, %error, "identity profile reconciliation failed")
                }
            }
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
        // The default tenant's administrators are its manifest's, or
        // `WADDLE_SERVER_ADMINS` when it has none. Their authority is made to
        // match before any account is reconciled, so an administrator removed
        // from the manifest is a plain member by then.
        let default_topology = crate::server::topology::TenantTopology {
            scope: state.default_tenant_scope(),
            services: service_domains.clone(),
            account_domain: account_domain.clone(),
        };
        if let Err(error) = crate::server::topology::provision_admin_authority(
            &state,
            &pubsub_storage,
            &default_topology,
            &[],
        )
        .await
        {
            warn!(error = %error, "Failed to provision the default tenant's administrators");
        }
        let default_membership =
            BootstrapMembershipConfig::for_admins(default_topology.scope.admins.clone());
        // The default tenant's accounts are on its runtime's database, the
        // deployment database in production (ADR-0022).
        let default_account_db = state
            .tenant_runtime(state.default_tenant_key().tenant_id())
            .map_or_else(
                || Arc::clone(&state.db_pool),
                |runtime| Arc::clone(&runtime.db),
            );
        if state.tenant_resolver.is_multi_tenant() {
            // Each tenant reconciles its own accounts in its own store; the
            // default tenant's are those of its account domain. The other
            // tenants are reconciled by their provisioning below.
            if let Err(error) = crate::server::bootstrap_membership::reconcile_tenant_accounts(
                default_account_db.global_actor(),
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
                default_account_db.global_actor(),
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
    // Under the restricted runtime role the owner phase has already prepared
    // every Push and notification store. Attach to them read-only; the owner
    // constructors below run DDL and provisioning the runtime role may not.
    let push_store: Arc<dyn waddle_xmpp::push::PushSubscriptionStore> = match &tenant_services {
        Some(services) => services.push_registration_store.clone(),
        None => Arc::new(
            DatabasePushRegistrationStore::try_new(state.db_pool.global().clone())
                .await
                .map_err(|error| {
                    anyhow::anyhow!("failed to initialize XEP-0357 storage: {error}")
                })?,
        ),
    };
    // Provision (or load) the VAPID signing key once at boot. The
    // signer is `Arc<dyn VapidSigner>` so the publish-job worker can
    // sign once per (kid, aud, sub) and share the JWT across the device
    // fan-out. If provisioning, integrity checks, or commit acknowledgement
    // fail, no signer is returned and this startup fails.
    let vapid_signer = if lineage_attested {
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
    let push_service = DatabasePushServiceStore::new_with_secret_key_and_pubsub(
        state.db_pool.global().clone(),
        server_config.session_key.as_bytes(),
        push_services.clone(),
        Arc::clone(&pubsub_storage),
    )
    .await
    .map_err(|error| anyhow::anyhow!("failed to initialize XMPP Push Service: {error}"))?
    .with_web_push_provider(vapid_signer, web_push_sender)
    .with_inbox_storage(Arc::clone(&state.inbox_storage));
    // One HTTP transport per provider serves every tenant: credentials ride in
    // each request. The default tenant uses the deployment environment below;
    // every other tenant resolves its own manifest credentials per delivery.
    let apns_sender: Arc<dyn waddle_xmpp::push::apns::ApnsSender> = Arc::new(
        waddle_xmpp::push::apns::HttpApnsSender::try_new()
            .map_err(|error| anyhow::anyhow!("failed to build APNs sender: {error}"))?,
    );
    let fcm_sender: Arc<dyn waddle_xmpp::push::fcm::FcmSender> = Arc::new(
        waddle_xmpp::push::fcm::HttpFcmSender::try_new()
            .map_err(|error| anyhow::anyhow!("failed to build FCM sender: {error}"))?,
    );
    let push_service =
        push_service.with_tenant_push_delivery(crate::push_service::TenantPushDelivery::new(
            Arc::clone(&apns_sender),
            Arc::clone(&fcm_sender),
            Arc::new(crate::push_service::FilePushCredentialLoader),
            server_config.tenancy.tenant_secrets_dir.clone(),
        ));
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
            info!(
                apns_topic = apns_config.topic.as_str(),
                "APNs delivery enabled for the XMPP Push Service"
            );
            push_service
                .with_apns_provider(
                    Arc::new(tokens),
                    Arc::clone(&apns_sender),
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
            info!(
                fcm_project_id = fcm_config.project_id.as_str(),
                fcm_app_id = fcm_config.app_id.as_str(),
                "FCM delivery enabled for the XMPP Push Service"
            );
            push_service.with_fcm_provider(
                Arc::new(tokens),
                Arc::clone(&fcm_sender),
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
    let notification_outbox = match &tenant_services {
        Some(services) => Arc::clone(&services.notification_outbox),
        None => Arc::new(
            NotificationOutboxStore::try_new(state.db_pool.global().clone())
                .await
                .map_err(|error| {
                    anyhow::anyhow!("failed to initialize notification candidate outbox: {error}")
                })?,
        ),
    };
    // Push initialization precedes outbox schema/adoption. Rebind only exact
    // accepted target tuples once canonical ancestry is available.
    push_service
        .adopt_notification_ancestry()
        .await
        .context("failed to adopt canonical notification ancestry")?;
    let notification_settings_projection = Arc::new(NotificationSettingsProjectionStore::new(
        pubsub_database_storage.database(),
    ));
    let dnd_projection = Arc::new(DndProjectionStore::new(pubsub_database_storage.database()));
    let dnd_reader = Arc::new(PepDndReader::with_system_clock(Arc::clone(&dnd_projection)));
    let notification_activity = Arc::new(
        NotificationActivityStore::try_new(state.db_pool.global().clone())
            .await
            .map_err(|error| {
                anyhow::anyhow!("failed to initialize notification activity projection: {error}")
            })?,
    );

    let blocking_storage: Arc<dyn waddle_xmpp::xep::xep0191::BlockingStorage> =
        Arc::new(DatabaseBlockingStorage::new(state.db_pool.global().clone()));
    let threads_storage: Arc<dyn crate::threads::storage::ThreadsStorage> = Arc::new(
        InboxBackedThreadsStorage::new(Arc::clone(&state.inbox_storage)),
    );
    // Tenants without their own services share these; each tenant reaches them
    // through its runtime.
    state
        .tenant_runtimes
        .bind_shared_ingress(crate::server::tenant_runtime::SharedIngressStores {
            mam_storage: Arc::clone(&mam_storage),
            pending_delivery_storage: Arc::clone(&pending_delivery_storage),
            blocking_storage: Arc::clone(&blocking_storage),
            threads_storage: Arc::clone(&threads_storage),
            push_store: Arc::clone(&push_store),
        });
    let caps_resolver = Arc::new(CapsResolver::default());

    let provider_ingress = Arc::new(
        ProviderIngressRegistry::from_env()
            .map_err(|error| anyhow::anyhow!("failed to load provider webhook config: {error}"))?,
    );
    let provider_dispatch_tasks = ProviderDispatchTracker::new();
    let ingress = open_ingress_authority(server_config, &state).await?;
    let closed_ingress = Arc::new(IngressAuthority::closed().await?);
    let closed_tenant = state.tenant_runtimes.closed().await?;
    let websocket_state = Arc::new(WebSocketState {
        #[cfg(feature = "test-support")]
        sasl2_test_capability: false,
        room_listings: Default::default(),
        muji_session_rooms: Default::default(),
        co_hosted: Default::default(),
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
                threads_storage,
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
                closed_ingress,
                closed_tenant,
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
    crate::server::routes::websocket::co_hosted::CoHosted::attach(&websocket_state);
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
    // Each tenant opened with its own services gets its ingress authority,
    // and the authority's maintenance, now (ADR-0022); one opened later gets
    // it when it is installed.
    let _ = websocket_state.served_ingress();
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
    if let Some(sfu) = websocket_state.deps.protocol.sfu.as_ref() {
        super::call_tenant_gauge::spawn(
            Arc::clone(sfu),
            Arc::clone(&websocket_state.deps.app_state.tenant_resolver),
        );
    }
    if lineage_attested {
        if let Some(manager) = state.call_binding_manager() {
            crate::call_binding_runtime::CallBindingManager::spawn(
                manager,
                websocket_state.deps.shutdown.stop_token(),
                Arc::new(crate::call_binding_runtime::confirmed_destroyed_bindings_from_env()?),
            );
        }
    }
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
        RoomObservationActors::start(&websocket_state).await?;
    } else {
        // Observer configuration and recovery write through lineage-guarded
        // transactions. Keep an unattested node alive for diagnostics without
        // initializing the observer store or enabling observation admission.
        warn!("skipping room observation startup: lineage attestation failed");
    }
    Ok(websocket_state)
}

async fn create_pending_delivery_storage(
    xmpp_config: &XmppConfig,
    global_db: &Database,
    state: &Arc<AppState>,
) -> Result<Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>> {
    let pending_delivery_url = xmpp_config.pending_delivery_database_url.clone();
    if pending_delivery_url.is_ephemeral_fallback() && global_db.is_in_memory_sqlite() {
        warn!(
            "Neither WADDLE_XMPP_PENDING_DELIVERY_DATABASE_URL nor \
             WADDLE_DATABASE_URL is set; falling back to in-memory SQLite. \
             Offline DMs queued via XEP-0160 will NOT survive restart. \
             Set WADDLE_DATABASE_URL to a SQLite path \
             for durable offline delivery (issue #209)."
        );
    }
    let storage =
        create_ingress_pending_storage(pending_delivery_url.as_deref(), global_db).await?;
    let database = storage.database();
    if database.is_in_memory_sqlite() {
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

/// Pending rows and ingress receipts must be written in the same database.
/// Validate configured locations before initializing any store-owned schema.
async fn create_ingress_pending_storage(
    database_url: Option<&str>,
    global: &Database,
) -> Result<DatabasePendingDeliveryStorage> {
    ensure_ingress_storage_colocation(database_url, global).await?;
    // Sharing the pool also preserves private in-memory SQLite identity.
    Ok(DatabasePendingDeliveryStorage::from_database(
        global.clone(),
        waddle_xmpp::pending_delivery::QuotaPolicy::default_policy(),
    )
    .await?)
}

#[derive(Debug, thiserror::Error)]
enum IngressColocationError {
    #[error("Storage and ingress must share one durable SQLite database")]
    SqliteDatabase,
}

/// Reject split stores before initializing schemas or hydrating retained sessions.
async fn ensure_ingress_storage_colocation(
    database_url: Option<&str>,
    global: &Database,
) -> Result<()> {
    {
        if database_url.is_some_and(|url| url != global.database_url()) {
            return Err(IngressColocationError::SqliteDatabase.into());
        }
    }
    Ok(())
}
