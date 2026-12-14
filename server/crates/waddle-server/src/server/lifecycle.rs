//! Implementation behind the parent module facade.

use super::durable_membership;
#[cfg(feature = "test-support")]
use super::http;
use super::info;
use super::room_registry_gauge;
use super::session_janitors;
use super::start_acme_runtime;
use super::tenant_storage::TenantStorage;
use super::Arc;
use super::PermissionActor;
#[cfg(feature = "test-support")]
use super::ResolvedXmppDatabaseUrl;
use super::Result;
use super::ServerConfig;
use super::SocketAddr;
use super::Spawn;
use super::XmppConfig;
use super::{ensure_fixed_test_account, fixed_test_account_enabled};
use super::{start_http_server, HttpServerDeps};
use super::{AppState, AppStateDeps};

/// Start HTTP and XMPP services with inherited listeners and graceful shutdown.
///
/// On SIGTERM: graceful drain and exit.
/// On SIGQUIT: record restart intent, then drain and exit.
pub async fn start(
    storage: TenantStorage,
    server_config: ServerConfig,
    lineage_config: crate::config::LineageConfig,
    inherited: Option<waddle_ecdysis::ListenerSet>,
) -> Result<crate::telemetry::MetricsFlush> {
    let xmpp_config = XmppConfig::from_env()
        .map_err(|error| anyhow::anyhow!("Failed to load XMPP configuration: {}", error))?;

    start_with_config(
        storage,
        xmpp_config,
        server_config,
        lineage_config,
        inherited,
    )
    .await
}

/// Start both HTTP and XMPP servers with explicit configuration.
///
/// On graceful exit, returns the outcome of the pre-exit metrics flush
/// so `main` can pass it to `telemetry::shutdown`.
pub async fn start_with_config(
    storage: TenantStorage,
    xmpp_config: XmppConfig,
    server_config: ServerConfig,
    lineage_config: crate::config::LineageConfig,
    mut inherited: Option<waddle_ecdysis::ListenerSet>,
) -> Result<crate::telemetry::MetricsFlush> {
    let fallback_xmpp_domain: jid::DomainPart = xmpp_config.domain.parse().map_err(|err| {
        anyhow::anyhow!("invalid WADDLE_XMPP_DOMAIN {:?}: {err}", xmpp_config.domain)
    })?;
    let deployment_operators = server_config
        .tenancy
        .deployment_operators_file
        .clone()
        .map(super::deployment_operators::DeploymentOperators::from);
    if let Some(operators) = &deployment_operators {
        operators
            .read(&fallback_xmpp_domain)
            .await
            .map_err(|error| {
                anyhow::anyhow!("invalid WADDLE_DEPLOYMENT_OPERATORS_FILE: {error}")
            })?;
    }
    // Set up Ecdysis graceful shutdown coordinator
    let shutdown = waddle_ecdysis::GracefulShutdown::from_env();
    let stop_token = shutdown.stop_token();
    let sm_drain_complete = tokio_util::sync::CancellationToken::new();
    let connections_drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // #2046 W1.10: one enclosing shutdown deadline, started by the first
    // observer of SIGTERM/SIGQUIT. HTTP/Q6 derive their limits from it. The
    // chart's grace-period floor adds the same terms.
    let shutdown_deadline = crate::shutdown_deadline::ShutdownDeadline::new(
        crate::shutdown_deadline::ShutdownBudget::new(
            session_janitors::max_drain_duration_from_env(),
        ),
    );

    // S2S is off unless configured. Its snapshot, with every credential,
    // trust profile and limit, is loaded and validated before any S2S
    // socket exists; while it is off nothing S2S is read, bound or dialled.
    // Its local domains and trusted homes are checked against the active
    // tenants once the routing table that names them exists.
    let s2s_config = crate::s2s::conn::load_enabled_config().await?;

    // Acquire listeners: inherited from parent process, or bind fresh.
    // Two explicit paths — no silent fallback.
    let mut s2s_listener = None;
    let http_listener = if let Some(ref mut set) = inherited {
        // Launcher inheritance path: all listeners MUST be inherited. The
        // `s2s` listener is taken only when S2S listens, and only when it
        // is bound to the configured `listen` address, which must be
        // loopback unless the peer scope is public; an inherited `s2s`
        // descriptor without `listen` is left over and fails startup below.
        let s2s_listen = s2s_config
            .as_ref()
            .and_then(|config| config.listen().map(|address| (config, address)));
        if let Some((config, address)) = s2s_listen {
            let listener = set.take(crate::s2s::conn::S2S_LISTENER_NAME);
            crate::s2s::conn::check_inherited_listener_in(
                address,
                listener.local_addr()?,
                config.admission().scope(),
            )?;
            s2s_listener = Some(listener);
        }
        set.take("http")
    } else {
        if let Some(address) = s2s_config.as_ref().and_then(|config| config.listen()) {
            let listener = tokio::net::TcpListener::bind(address).await?;
            info!(addr = ?listener.local_addr().ok(), "Bound S2S listener");
            s2s_listener = Some(listener);
        }
        // Cold start path: bind listeners fresh
        let http_addr: SocketAddr = std::env::var("WADDLE_HTTP_ADDR")
            .unwrap_or_else(|_| "0.0.0.0:3000".to_string())
            .parse()
            .unwrap_or_else(|_| "0.0.0.0:3000".parse().expect("Valid fallback HTTP address"));
        let http = tokio::net::TcpListener::bind(http_addr).await?;
        if let Ok(addr) = http.local_addr() {
            info!(addr = %addr, "Bound HTTP listener");
        } else {
            info!(addr = %http_addr, "Bound HTTP listener");
        }

        http
    };

    // If we inherited, verify we consumed everything
    if let Some(set) = inherited {
        set.assert_empty();
    }

    // The deployment-wide database is the default tenant's own (ADR-0022):
    // every consumer that has not moved to its tenant's runtime keeps
    // working on the default tenant's file.
    let default_services = Arc::clone(storage.default_services());
    let db_pool = Arc::clone(&default_services.db);
    crate::muc_destroy_completion_outbox::MucDestroyCompletionOutboxStore::try_new(
        db_pool.global().clone(),
    )
    .await
    .map_err(|error| {
        anyhow::anyhow!("failed to initialize MUC destroy completion outbox: {error}")
    })?;
    // Every account provisioning, session creation and offline-store write
    // reads the ledger of retired JIDs; a role that cannot is refused here,
    // by name, before any of them runs. Each other tenant's database is
    // checked when it is opened (`tenant_storage::open_verified`).
    crate::auth::retirement::verify_ledger_readable(db_pool.global()).await?;
    let global_db = Arc::new(db_pool.global().clone());
    let default_tenant = server_config
        .tenancy
        .resolved_default_tenant_id(&xmpp_config.domain)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    if default_tenant != *storage.default_tenant() {
        return Err(anyhow::anyhow!(
            "storage was opened for tenant '{}' but the default tenant is '{default_tenant}'",
            storage.default_tenant()
        ));
    }
    // `WADDLE_SERVER_ADMINS` names the administrators of a deployment that
    // runs without a tenant manifest; the default tenant's own manifest, when
    // present, supersedes it. An entry that is not a canonical bare JID of the
    // account domain fails configuration load here, before any membership is
    // provisioned from it.
    let default_admins = super::tenant_admins::TenantAdmins::from_env(&fallback_xmpp_domain)
        .map_err(|error| anyhow::anyhow!("{}: {error}", super::tenant_admins::SERVER_ADMINS_ENV))?;
    let fallback_tenant = super::tenant_routing::ResolvedTenant::from_static_defaults(
        default_tenant.clone(),
        &server_config.base_url,
        &xmpp_config.public_websocket_url,
        fallback_xmpp_domain,
        xmpp_config.muc_domain.clone(),
        xmpp_config.spaces_jid.clone(),
        default_admins,
    )?
    .with_gif_proxy_origin(server_config.gif_proxy_origin.clone());
    let deployment_call_settings = super::tenant_call_settings::DeploymentCallSettings::from_env()?;
    let manifest_set = match server_config.tenancy.tenants_dir.as_deref() {
        Some(dir) => {
            let set = super::tenancy_bootstrap::load_tenant_manifest_set(dir).await?;
            if set.is_none() {
                info!(path = %dir.display(), "WADDLE_TENANTS_DIR does not exist yet; skipping manifest scan");
            }
            set
        }
        None => None,
    };
    // A purge request present at boot is acted on by the first reload pass, so
    // the reloader must not treat the boot snapshot as already applied.
    let initial_tenants_digest = manifest_set
        .as_ref()
        .filter(|set| set.purge_requests.is_empty())
        .map(|set| set.digest);
    // Only manifests the routing table accepts reach authorization or
    // storage provisioning: a rejected manifest never registers an OpenFGA
    // store reference or creates a tenant store. The default tenant's own
    // manifest is the one the server cannot run without.
    let (mut tenant_manifests, accepting) = match &manifest_set {
        Some(set) => {
            let (accepting, rejected) =
                super::tenant_routing::TenantHostResolver::multi_tenant_isolated_in(
                    fallback_tenant.clone(),
                    &set.manifests,
                    super::tenant_sfu::TenantSfuEnvironment::for_deployment(
                        server_config.tenancy.tenant_secrets_dir.clone(),
                    )?,
                    deployment_call_settings.clone(),
                );
            if let Some(file) = accepting.default_tenant_file_rejection(&set.rejected_files) {
                return Err(anyhow::anyhow!(
                    "the manifest {} of the default tenant '{default_tenant}' is unusable",
                    file.path.display()
                ));
            }
            if let Some(rejection) = accepting.default_tenant_rejection(&rejected) {
                return Err(anyhow::anyhow!(
                    "the manifest of the default tenant '{default_tenant}' is rejected: {}",
                    rejection.error
                ));
            }
            // A tenant that is served without a hostname or its calls is
            // rejected again, and recorded, when the resolver is built below.
            for rejection in rejected.iter().filter(|rejection| rejection.disabled) {
                rejection.record();
            }
            (accepting.snapshot()?.accepted_manifests(), Some(accepting))
        }
        None => (Vec::new(), None),
    };
    let extra_openfga_stores =
        super::tenancy_bootstrap::extract_openfga_store_refs(&tenant_manifests)?;
    let (permission_actor_impl, broker_permission_backend) =
        if server_config.resolved_authz_backend().is_none() && fixed_test_account_enabled() {
            (PermissionActor::new_for_tests(Arc::clone(&global_db)), None)
        } else {
            PermissionActor::from_authz_config_with_broker_backend(
                &server_config.authz_config(),
                || {
                    server_config
                        .tenancy
                        .resolved_default_tenant_id(&xmpp_config.domain)
                },
                &extra_openfga_stores,
            )
            .await?
        };
    // Every accepted manifest tenant gets its own database; one whose file
    // cannot be provisioned or verified is disabled alone.
    let wanted_tenants: Vec<waddle_broker_core::identity::TenantId> = tenant_manifests
        .iter()
        .filter_map(|manifest| {
            waddle_broker_core::identity::TenantId::parse(&manifest.tenant_id).ok()
        })
        .collect();
    let mut opened_tenants = storage.open_tenants(wanted_tenants).await;
    // Rows the deployment's database holds for a tenant with its own
    // database move there once, before anything serves (ADR-0022). A tenant
    // whose rows did not all move is disabled, as one whose database did
    // not open is.
    if let Some(accepting) = &accepting {
        storage
            .move_stranded_rows(&mut opened_tenants, &|address| {
                accepting
                    .tenant_for_jid(address)
                    .map(|tenant| tenant.tenant_id)
            })
            .await;
    }
    let accepted_tenants = tenant_manifests.len();
    tenant_manifests.retain(|manifest| {
        let Ok(tenant_id) = waddle_broker_core::identity::TenantId::parse(&manifest.tenant_id)
        else {
            return true;
        };
        tenant_id == default_tenant
            || opened_tenants
                .iter()
                .any(|(opened, _, _)| *opened == tenant_id)
    });
    let tenant_disabled_at_boot = tenant_manifests.len() < accepted_tenants;
    // No host-grant scope is enrolled, so nothing is managed.
    let host_grants = crate::permissions::host_grant::HostGrantGate::default();
    // The resolver is built before the permission actor so the actor holds it
    // from its first message: its legacy host-grant refusals resolve a tenant's
    // channels and Spaces to room addresses with it, and an actor without one
    // refuses them.
    let tenant_resolver = if server_config.tenancy.tenants_dir.is_some() {
        if std::env::var("WADDLE_CORS_ORIGINS").is_ok_and(|value| !value.trim().is_empty()) {
            tracing::warn!(
                "WADDLE_CORS_ORIGINS is ignored on a multi-tenant server: each tenant trusts its own hosts and manifest corsOrigins"
            );
        }
        // `tenant_manifests` holds the accepted manifests whose stores
        // provisioned, so nothing is rejected here.
        let (resolver, rejected) =
            super::tenant_routing::TenantHostResolver::multi_tenant_isolated_in(
                fallback_tenant.clone(),
                &tenant_manifests,
                super::tenant_sfu::TenantSfuEnvironment::for_deployment(
                    server_config.tenancy.tenant_secrets_dir.clone(),
                )?,
                deployment_call_settings,
            );
        super::tenant_routing::record_rejections(&rejected);
        // The default host (from WADDLE_BASE_URL) must be served by a tenant
        // manifest: otherwise it is routed with no corsOrigins of any tenant.
        let default_host_covered = resolver
            .snapshot()
            .map_err(|err| anyhow::anyhow!("tenant routing table unavailable: {err}"))?
            .get_by_host(&fallback_tenant.canonical_host)
            .is_some_and(|routed| {
                tenant_manifests.iter().any(|manifest| {
                    manifest.tenant_id == routed.tenant_id.as_str()
                        && manifest.hostnames.iter().any(|host| {
                            host.trim_end_matches('.')
                                .eq_ignore_ascii_case(&fallback_tenant.canonical_host)
                        })
                })
            });
        if !default_host_covered {
            return Err(anyhow::anyhow!(
                "the default host '{}' (from WADDLE_BASE_URL) is not listed in the hostnames of any tenant manifest in WADDLE_TENANTS_DIR; add it to the hostnames of the default tenant '{}'",
                fallback_tenant.canonical_host,
                fallback_tenant.tenant_id
            ));
        }
        // A tenant disabled above is provisioned again by the reloader, with
        // its backoff, rather than only when the directory changes.
        if tenant_disabled_at_boot {
            resolver.note_reload_failure(initial_tenants_digest);
        }
        Arc::new(resolver)
    } else {
        // The only tenant's `corsOrigins` are `WADDLE_CORS_ORIGINS`.
        Arc::new(super::tenant_routing::TenantHostResolver::single_tenant_in(
            fallback_tenant.with_cors_origins(server_config.trusted_web_origins.extra_origins()),
            deployment_call_settings,
        ))
    };
    let permission_actor_impl =
        permission_actor_impl.with_tenant_resolver(Arc::clone(&tenant_resolver));
    let served_tenants =
        super::tenant_routing::served_tenants_of_resolver(Arc::clone(&tenant_resolver));
    if let Some(config) = &s2s_config {
        // An identity-only tenant withholds its MUC and Spaces domains on
        // purpose; they are not a tenant that failed to load.
        let withheld: std::collections::HashSet<String> = tenant_resolver
            .active_tenants()
            .iter()
            .filter(|tenant| tenant.identity_only)
            .flat_map(|tenant| {
                [
                    tenant.muc_domain.to_string(),
                    tenant.spaces_jid.domain().to_string(),
                ]
            })
            .collect();
        let unserved: Vec<String> =
            crate::s2s::conn::unserved_local_domains(config, &served_tenants)
                .into_iter()
                .filter(|domain| !withheld.contains(domain))
                .collect();
        if !unserved.is_empty() {
            tracing::warn!(
                domains = ?unserved,
                "S2S local domains no active tenant serves are not reachable over S2S; their tenants did not load"
            );
        }
        check_trusted_homes(config, &tenant_resolver)?;
    }
    let permission_actor_impl = with_replica_privileged_issuance(
        permission_actor_impl,
        &xmpp_config,
        s2s_config.as_deref(),
        Some(&*tenant_resolver),
    );
    info!(
        backend = permission_actor_impl.backend_name(),
        "Permission backend configured"
    );
    let permission_actor = crate::permissions::PermissionActor::spawn(permission_actor_impl);
    permission_actor
        .ask(crate::permissions::EnsureSchema)
        .await
        .map_err(|error| anyhow::anyhow!("Failed to ensure permission schema: {}", error))?;
    // Refuse to serve an authorization store written by another ID encoding;
    // see `permissions::authz_incarnation`. The error names no identifiers.
    permission_actor
        .ask(crate::permissions::EnsureAuthzCodecIncarnation)
        .await
        .map_err(|error| {
            anyhow::anyhow!("Authorization store is not usable with this server: {error}")
        })?;
    // Record the schema version only in a store the codec guard accepted, so
    // a refused store gains no version marker; see
    // `permissions::authz_schema_version`.
    permission_actor
        .ask(crate::permissions::RecordAuthzSchemaVersion)
        .await
        .map_err(|error| {
            anyhow::anyhow!("Failed to record the permission schema version: {error}")
        })?;
    // The host-grant restore fence runs when the ingress authority attaches
    // to the grant store     // Membership reconciliation (reads every user row and provisions
    // permission tuples) moved behind the startup lineage attestation gate
    // in `create_websocket_state` — it mutates application state and must
    // not run against a database this node cannot vouch for.
    // The inbox, Spaces, link and PubSub stores are the default tenant's, on
    // its own database.
    let inbox_storage: Arc<dyn waddle_xmpp::inbox::storage::InboxStorage> =
        default_services.inbox_storage.clone();
    let spaces_metadata_store: Arc<dyn crate::spaces_metadata::SpacesMetadataStore> =
        default_services.spaces_metadata_store.clone();
    let channel_space_link_store: Arc<dyn crate::channel_space_links::ChannelSpaceLinkStore> =
        default_services.channel_space_link_store.clone();
    // Build the shared XEP-0060 PubSub/PEP storage and the MUC
    // (XEP-0045) room registry here so the resulting handles live on
    // `AppState`. Admin V2 handlers reach them via `state.*` instead of
    // threading per-connection `ProtocolServices` references through
    // every site that mutates rooms or pubsub nodes. The concrete
    // `DatabasePubSubStorage` handle is also passed onward into the
    // HTTP server so the notification-settings projection can read the
    // same database without re-opening it.
    let pubsub_database_storage = Arc::clone(&default_services.pubsub_storage);
    let pubsub_storage: Arc<dyn waddle_xmpp::pubsub::PubSubStorage> =
        pubsub_database_storage.clone();
    // #807: spawn the registry behind the instrumented, explicitly-bounded
    // handle (named bounded mailbox + per-request reply timeout + typed errors),
    // and start the periodic mailbox-depth gauge. The shared graph still stores
    // the underlying `ActorRef`, so existing call sites are unchanged.
    // #1135: hydrate every freshly spawned RoomActor's durable inbox
    // recipient set from the permission tuples, so offline channel
    // members keep receiving inbox rows / notification candidates
    // across deploys and actor respawns.
    let tenant_membership_source = Arc::new(
        durable_membership::PermissionDurableMembershipSource::new(permission_actor.clone()),
    );
    let durable_membership_source: Arc<dyn waddle_xmpp::muc::affiliation::DurableMembershipSource> =
        tenant_membership_source.clone();
    let server_hats = waddle_xmpp::xep::xep0317::ServerHats::default();
    let room_registry_handle = waddle_xmpp::muc::RoomRegistry::spawn(
        xmpp_config.muc_domain.to_string(),
        server_config.occupant_id_secret.clone(),
        server_hats.clone(),
        Some(durable_membership_source),
    );
    room_registry_gauge::spawn(room_registry_handle.clone(), stop_token.clone());
    let room_registry = room_registry_handle.actor_ref().clone();

    // The typed node lifecycle starts in `Starting` and is promoted to
    // `Serving` once every critical service is armed.
    let node_lifecycle = crate::node_lifecycle::NodeLifecycle::starting();
    let lifecycle_on_shutdown = node_lifecycle.clone();
    let stop_token_for_lifecycle = stop_token.clone();
    let deadline_on_shutdown = shutdown_deadline.clone();
    tokio::spawn(async move {
        stop_token_for_lifecycle.cancelled().await;
        deadline_on_shutdown.start();
        // A critical-service failure has already latched `Failed`; ordinary
        // Ecdysis shutdowns become `Draining` and are intentionally nonfatal.
        lifecycle_on_shutdown.begin_drain();
    });
    // Create HTTP state (shares db_pool via Arc)
    let blob_storage = crate::storage::build_blob_storage()
        .map_err(|e| anyhow::anyhow!("Failed to initialize blob storage: {}", e))?;
    let mut state = AppState::new_with_deps(AppStateDeps {
        db_pool: Arc::clone(&db_pool),
        blob_storage,
        inbox_storage: Arc::clone(&inbox_storage),
        spaces_metadata_store: Arc::clone(&spaces_metadata_store),
        channel_space_link_store: Arc::clone(&channel_space_link_store),
        pubsub_storage: Arc::clone(&pubsub_storage),
        room_registry: room_registry.clone(),
        spaces_jid: xmpp_config.spaces_jid.clone(),
        muc_domain: xmpp_config.muc_domain.clone(),
        occupant_id_secret: server_config.occupant_id_secret.clone(),
        server_hats,
        permission_actor: permission_actor.clone(),
        node_lifecycle: node_lifecycle.clone(),
        max_websocket_connections: server_config.max_websocket_connections,
        lineage_config: lineage_config.clone(),
    });
    state.host_grants = host_grants;
    state.broker_permission_backend = broker_permission_backend.clone();
    state.tenant_resolver = Arc::clone(&tenant_resolver);
    state.deployment_operators = deployment_operators;
    // Each tenant runtime is built on its own database from the start.
    if let Ok(mut own) = state.tenant_services.write() {
        own.insert(default_tenant.clone(), Arc::clone(&default_services));
        for (tenant_id, services, _) in &opened_tenants {
            own.insert(tenant_id.clone(), Arc::clone(services));
        }
    }
    state.reconcile_tenant_runtimes();
    // A fixed account is seeded on its own tenant's database, so it waits for
    // the runtimes.
    ensure_fixed_test_account(&state, &xmpp_config).await?;
    tenant_membership_source.attach_tenant_resolver(Arc::clone(&tenant_resolver));
    // Host-grant decisions about remote principals read the snapshot this
    // replica runs; while S2S is off they admit no remote domain.
    state.s2s_federation = s2s_config
        .as_deref()
        .map(crate::permissions::host_grant::FederationSnapshot::of);
    let state = Arc::new(state);
    if let Some(tenants_dir) = server_config.tenancy.tenants_dir.clone() {
        super::tenant_routing::spawn_tenants_dir_reloader(
            tenants_dir,
            initial_tenants_digest,
            Arc::clone(&tenant_resolver),
            Some(storage.provisioner(Arc::clone(&state))),
            broker_permission_backend,
            stop_token.clone(),
            server_config.tenancy.tenants_dir_resync_interval(),
        );
    }
    super::tenant_runtime::spawn_tenant_runtime_reconciler(Arc::clone(&state), stop_token.clone());
    for matched in storage
        .adopt_matched()
        .into_iter()
        .chain(opened_tenants.iter().filter_map(|(_, _, matched)| *matched))
    {
        state.note_lineage_adopt_match(matched);
    }
    // The default tenant's database is the one durable boundary: every store
    // of the deployment-wide state lives in it.
    register_tenant_lineage(&state, default_services.db.global().clone());
    let websocket_mam_storage: Arc<dyn waddle_xmpp::mam::MamStorage> =
        default_services.mam_storage.clone();
    let acme_runtime = start_acme_runtime(&xmpp_config, stop_token.clone());

    // Start HTTP server
    let http_state = state.clone();
    let http_mam_storage = websocket_mam_storage;
    let http_server_config = server_config.clone();
    let http_xmpp_config = xmpp_config.clone();
    let http_shutdown_handle = shutdown.handle();
    let acme_http01_challenge_service = acme_runtime
        .as_ref()
        .map(|runtime| runtime.http01_challenge_service.clone());
    // Coordinates the Q6 SM-drain task's completion back to the HTTP
    // server's graceful_shutdown closure. The drain task notifies on
    // exit (RAII guard); the HTTP graceful_shutdown awaits it after
    // stop_token cancels so axum doesn't tear down mid-drain.
    let drain_complete = Arc::new(tokio::sync::Notify::new());
    let http_drain_complete = Arc::clone(&drain_complete);
    let http_pubsub_database_storage = Arc::clone(&pubsub_database_storage);
    let http_shutdown_deadline = shutdown_deadline.clone();
    // With S2S enabled, the router is the remote route of local entities
    // and the stanza sink of inbound streams. Its pending IQ correlations
    // live in the global database, which every replica shares.
    super::admin_listener::spawn_from_env(
        Arc::clone(&tenant_resolver),
        Arc::clone(&state.companion_shared_sfu),
        stop_token.clone(),
    )
    .await;
    if let Some(config) = s2s_config.as_ref() {
        spawn_s2s_credential_reload(Arc::clone(config), stop_token.clone());
    }
    let s2s_router = match s2s_config.as_ref() {
        Some(config) => Some(start_s2s_router(
            Arc::clone(config),
            served_tenants.clone(),
            db_pool.global().clone(),
            stop_token.clone(),
        )?),
        None => None,
    };
    // The S2S service starts draining when the process stop token fires,
    // after the router's shutdown notices where a router runs, and is
    // joined below. It shares no lock, permit or task with HTTP.
    // Configured endpoints, and DNS discovery through the system's name
    // servers when the configuration enables it (ADR-0020 D3).
    let s2s_resolver = s2s_config
        .as_ref()
        .map(|config| {
            crate::s2s::discovery::PeerEndpoints::for_config(std::sync::Arc::clone(config))
        })
        .transpose()?;
    let s2s_service = s2s_config.map(|config| {
        // With a router, the streams drain once the router has told the
        // remote occupants of this replica's rooms that it is stopping,
        // which it does when the process stop token fires; the notices
        // need the streams. Without one they drain on that token itself.
        let drain = crate::s2s::route::S2sRouter::service_stop(s2s_router.as_ref(), &stop_token);
        let mut options = crate::s2s::conn::ServiceOptions {
            stop: Some(drain),
            served: Some(served_tenants.clone()),
            resolver: s2s_resolver.map(|resolver| {
                std::sync::Arc::new(resolver)
                    as std::sync::Arc<dyn crate::s2s::conn::EndpointResolver>
            }),
            ..Default::default()
        };
        if let Some(router) = &s2s_router {
            options.sink = Arc::new(router.clone());
        }
        let service = crate::s2s::conn::S2sService::start(config, s2s_listener, options);
        if let Some(router) = &s2s_router {
            router.attach_transport(service.handle());
        }
        service
    });

    // Discovery queries must see the attached S2S transport on their first request.
    let http_s2s_router = s2s_router.clone();
    let http_handle = tokio::spawn(async move {
        start_http_server(HttpServerDeps {
            state: http_state,
            server_config: http_server_config,
            xmpp_config: http_xmpp_config,
            mam_storage: http_mam_storage,
            pubsub_database_storage: http_pubsub_database_storage,
            acme_http01_challenge_service,
            listener: http_listener,
            shutdown_handle: http_shutdown_handle,
            drain_complete: http_drain_complete,
            sm_drain_complete,
            shutdown_deadline: http_shutdown_deadline,
            connections_drained,
            s2s_router: http_s2s_router,
        })
        .await
    });

    info!("TCP XMPP listener disabled; serving WebSocket C2S only");

    // Run the Ecdysis shutdown lifecycle
    let shutdown_handle = tokio::spawn(async move {
        let signal = shutdown
            .run(|| async {
                // Replacement startup is managed by the supervisor/operator.
                info!("SIGQUIT received — draining for supervisor-managed restart");
            })
            .await;

        info!(signal = ?signal, "Shutdown lifecycle complete");
    });

    // Await the HTTP serving task, whose graceful-shutdown closure waits
    // for the SM Q6 drain notification. Its forced deadline can end this
    // wait without proving that every connection or drain task completed.
    let result = match http_handle.await {
        Ok(Ok(())) => {
            info!("HTTP server stopped (graceful drain complete)");
            Ok(())
        }
        Ok(Err(e)) => {
            // Startup failed (e.g. the lineage attestation gate exiting on
            // an unreachable database) rather than a signal firing: cancel
            // the stop token.
            stop_token.cancel();
            Err(e)
        }
        Err(e) => {
            stop_token.cancel();
            Err(anyhow::anyhow!("HTTP server task failed: {}", e))
        }
    };
    // Join every S2S connection task within what remains of the shutdown
    // budget; the service has been draining since the stop token fired.
    if let Some(service) = s2s_service {
        service
            .shutdown(shutdown_deadline.start().remaining())
            .await;
    }
    // The router's workers stopped taking stanzas once its shutdown
    // notices were written or had their time; join them within what
    // remains.
    if let Some(router) = s2s_router {
        router.shutdown(shutdown_deadline.start().remaining()).await;
    }

    // Issue #1388: the drain just awaited above (SM/Q6 via `http_handle`)
    // increments counters and histograms — including the tail-end-only
    // `xmpp.sm.drain_timeout` — right up to the moment it returns. Flush the observations available after the bounded waits:
    // there may be no periodic export before exit, and a detached task
    // that outlasted its wait may still emit later observations.
    let metrics_flush = crate::telemetry::flush_metrics_before_exit().await;

    // Tear down the shutdown lifecycle task so we don't dangle.
    // If HTTP exited on its own (error path) before any signal
    // arrived, `shutdown_handle.await` would block on
    // `shutdown.run()` indefinitely.
    shutdown_handle.abort();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), shutdown_handle).await;
    validate_node_shutdown(&node_lifecycle)?;
    info!("Shutdown waits finished");
    result.map(|()| metrics_flush)
}

/// An owner can signal the fatal fence before it obtains the lifecycle write
/// lock. Do not report successful shutdown while that latch is still pending.
pub(super) fn validate_node_shutdown(
    lifecycle: &crate::node_lifecycle::NodeLifecycle,
) -> Result<()> {
    let fatal = lifecycle.fatal_fence_token();
    if let Some(failure) = lifecycle.pending_websocket_owner_failure() {
        anyhow::bail!("critical node failure; cleanup completion is unconfirmed: {failure:?}");
    }
    if let Some(failure) = lifecycle.critical_failure() {
        anyhow::bail!("critical node failure; cleanup completion is unconfirmed: {failure:?}");
    }
    if let Some(failure) = lifecycle.pending_websocket_owner_failure() {
        anyhow::bail!("critical node failure; cleanup completion is unconfirmed: {failure:?}");
    }
    if fatal.is_cancelled() {
        anyhow::bail!("fatal node fence signalled; cleanup completion is unconfirmed");
    }
    Ok(())
}

#[cfg(feature = "test-support")]
pub(crate) async fn register_inbox_lineage(
    state: &AppState,
    startup: &http::InboxStartup,
) -> Result<()> {
    use crate::db::lineage::DurableStore;

    bootstrap_and_register_store_lineage(state, DurableStore::Inbox, startup.storage().database())
        .await
}

/// Bootstrap DDL plus the one-shot operator action for one durable boundary.
///
/// `Adopt` uses the matched-or-skip engine call: several stores usually share
/// one database (one `_lineage` row), so only the boundary whose row holds a
/// listed UUID rotates; everywhere else this is read-only. Matches are
/// recorded on `AppState` so the startup gate can fail loudly when an
/// `adopt=` entry matched no boundary at all.
pub(crate) async fn bootstrap_store_lineage(
    state: &AppState,
    store: crate::db::lineage::DurableStore,
    database: crate::db::Database,
) -> Result<()> {
    let config = &state.lineage_config;
    if matches!(
        config.action,
        Some(crate::db::lineage::LineageAction::Enroll)
    ) {
        info!(store = %store, "enrolling database lineage");
    }
    let matched = crate::db::bootstrap::bootstrap_store_owner(&database, config).await?;
    if let Some(matched) = matched {
        info!(store = %store, matched = %matched, "adopted database lineage");
        state.note_lineage_adopt_match(matched);
    } else if matches!(
        config.action,
        Some(crate::db::lineage::LineageAction::Adopt(_))
    ) {
        info!(
            store = %store,
            "lineage adopt action did not name this boundary; leaving it untouched"
        );
    }
    Ok(())
}

#[cfg(feature = "test-support")]
pub(in crate::server) async fn bootstrap_and_register_store_lineage(
    state: &AppState,
    store: crate::db::lineage::DurableStore,
    database: crate::db::Database,
) -> Result<()> {
    // Ephemeral classification must follow the opened handle's real backend,
    // not env-var presence: a missing per-store URL may still resolve to the
    // durable global `WADDLE_DATABASE_URL`.
    if database.is_in_memory_sqlite() {
        state.register_lineage_ephemeral(store);
    } else {
        bootstrap_store_lineage(state, store, database.clone()).await?;
        state.register_lineage_database(store, database);
    }
    Ok(())
}

/// Every trusted home of every active tenant must be a remote domain host
/// grants can be issued to (ADR-0020 D8): neither the tenant's account
/// domain nor a domain of one of its services, the call mixer included. The
/// snapshot's loader refuses the domains it names as local; this refuses the
/// service domains it does not know, and a service domain that is not
/// canonical, which no issuance policy can be built from. A tenant whose
/// XMPP domain is not canonical is refused later in startup, with its own
/// error.
fn check_trusted_homes(
    config: &crate::s2s::config::S2sConfig,
    resolver: &crate::server::tenant_routing::TenantHostResolver,
) -> anyhow::Result<()> {
    use crate::permissions::host_grant::FederationSnapshot;
    for tenant in resolver.active_tenants() {
        let Some(principals) = tenant_principals(
            tenant.xmpp_domain.as_str(),
            Some(FederationSnapshot::of(config)),
            Some(resolver),
        ) else {
            continue;
        };
        tenant
            .service_domains()
            .host_grant_issuance_policy(&principals)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "S2S configuration: a trusted home of tenant '{}' names a domain of one of \
                     its services, or a service domain is not canonical",
                    tenant.tenant_id
                )
            })?;
    }
    Ok(())
}

/// The principals the tenant whose accounts live at `account_domain` decides
/// grants under: its own domain, `federation` and its own trusted homes.
/// `None` when the domain is not canonical.
fn tenant_principals(
    account_domain: &str,
    federation: Option<crate::permissions::host_grant::FederationSnapshot>,
    resolver: Option<&crate::server::tenant_routing::TenantHostResolver>,
) -> Option<crate::permissions::host_grant::PrincipalPolicy> {
    use crate::permissions::host_grant::{PrincipalPolicy, ServedAccountDomains};
    use crate::server::tenant_routing::TenantTrustedHomes;
    let account = waddle_xmpp::identity::CanonicalDomain::parse_canonical(account_domain).ok()?;
    Some(
        PrincipalPolicy::new(ServedAccountDomains::new([account]), federation)
            .with_tenant_trusted_homes(resolver.map_or(TenantTrustedHomes::Snapshot, |resolver| {
                resolver.trusted_homes_of_account_domain(account_domain)
            })),
    )
}

/// `actor` deciding issuance of the privileged relations as this replica
/// does: the channel and Space owner and admin, the channel manager and
/// moderator, the Space moderator and the role manager are written only for
/// accounts of the served domain and of the trusted homes of the S2S
/// snapshot it runs (ADR-0020 D8). Startup builds the replica's actor with
/// it, and so does the test-support seam that stands for startup.
pub(crate) fn with_replica_privileged_issuance(
    actor: crate::permissions::PermissionActor,
    xmpp_config: &XmppConfig,
    s2s_config: Option<&crate::s2s::config::S2sConfig>,
    resolver: Option<&crate::server::tenant_routing::TenantHostResolver>,
) -> crate::permissions::PermissionActor {
    actor.with_privileged_issuance(replica_privileged_issuance(
        xmpp_config,
        s2s_config,
        resolver,
    ))
}

/// The accounts a privileged relation may be written for on this replica:
/// those of its account domain and of the trusted homes of the S2S snapshot
/// it runs, none while S2S is off (ADR-0020 D8). A deployment whose domains
/// are not canonical gets a policy that admits no account, so such a
/// relation is written for nobody rather than for anybody.
fn replica_privileged_issuance(
    xmpp_config: &XmppConfig,
    s2s_config: Option<&crate::s2s::config::S2sConfig>,
    resolver: Option<&crate::server::tenant_routing::TenantHostResolver>,
) -> crate::permissions::host_grant::IssuancePolicy {
    use crate::permissions::host_grant::{FederationSnapshot, IssuancePolicy};
    let Some(principals) = tenant_principals(
        &xmpp_config.domain,
        s2s_config.map(FederationSnapshot::of),
        resolver,
    ) else {
        return IssuancePolicy::default();
    };
    crate::server::routes::websocket::XmppServiceDomains::new(
        &xmpp_config.domain,
        xmpp_config.muc_domain.as_str(),
        xmpp_config.spaces_jid.domain().as_str(),
    )
    .host_grant_issuance_policy(&principals)
    .unwrap_or_default()
}

/// The router's bounds under `config`: its defaults, with the pair queues
/// the snapshot's `[limits] max_pair_queues` allows. Half of them may be
/// opened for what remote senders ask for, as by default.
fn router_limits(config: &crate::s2s::config::S2sConfig) -> crate::s2s::route::RouterLimits {
    let pairs = config.limits().max_pair_queues;
    crate::s2s::route::RouterLimits {
        peer_queues: pairs,
        reply_queues: (pairs / 2).max(1),
        ..crate::s2s::route::RouterLimits::default()
    }
}

/// How often the S2S certificate and key files are re-read. Renewals happen
/// weeks before expiry, so a minute is prompt, and it is the order of the
/// time kubelet takes to refresh a mounted Secret.
const S2S_CREDENTIAL_RELOAD_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Re-read the S2S credentials until `stop` fires, so a renewed certificate,
/// or one that was not issued yet when the process started, is served without
/// a restart.
fn spawn_s2s_credential_reload(
    config: Arc<crate::s2s::config::S2sConfig>,
    stop: tokio_util::sync::CancellationToken,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(S2S_CREDENTIAL_RELOAD_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = interval.tick() => {}
            }
            let changed = config.reload_credentials().await;
            if !changed.is_empty() {
                tracing::info!(domains = changed.len(), "S2S credentials reloaded");
            }
        }
    });
}

/// The S2S router for an enabled S2S configuration: the destinations the
/// active tenants serve, read from the live routing table, and the shared
/// correlation and remote room tables in the global database.
fn start_s2s_router(
    config: Arc<crate::s2s::config::S2sConfig>,
    served: crate::s2s::route::ServedTenants,
    global: crate::db::Database,
    stop: tokio_util::sync::CancellationToken,
) -> anyhow::Result<crate::s2s::route::S2sRouter> {
    let limits = router_limits(&config);
    Ok(crate::s2s::route::S2sRouter::new(
        crate::s2s::route::RouterOptions {
            config,
            served,
            correlations: Arc::new(crate::s2s::route::SqlIqCorrelations::new(global.clone())),
            rooms: Arc::new(crate::s2s::route::SqlRemoteRoomStore::new(global)),
            limits,
            stop: Some(stop),
        },
    ))
}

/// Register the default tenant's database as the deployment's one durable
/// boundary: its `_lineage` row attests the whole tenant, and every other
/// store boundary aliases it (ADR-0022).
pub(in crate::server) fn register_tenant_lineage(state: &AppState, database: crate::db::Database) {
    use crate::db::lineage::DurableStore;

    state.register_lineage_probe(
        DurableStore::Tenant,
        Arc::new(crate::db::lineage::TenantLineageAttestor::new(database)),
    );
    for store in [
        DurableStore::Global,
        DurableStore::Mam,
        DurableStore::Sm,
        DurableStore::PendingDelivery,
        DurableStore::Inbox,
        DurableStore::Pubsub,
        DurableStore::SpacesMetadata,
        DurableStore::ChannelSpaceLinks,
    ] {
        state.register_lineage_alias(store, DurableStore::Tenant);
    }
}

#[cfg(feature = "test-support")]
/// Open PubSub storage at the configured location.
pub async fn create_pubsub_storage(
    _global: &crate::db::Database,
    location: &ResolvedXmppDatabaseUrl,
) -> Result<(Arc<crate::pubsub::DatabasePubSubStorage>, bool)> {
    let storage = crate::pubsub::build_database_pubsub_storage(location.clone_resolved_url())
        .await
        .map_err(|error| anyhow::anyhow!("failed to initialize PubSub storage: {error}"))?;
    Ok((storage, false))
}
