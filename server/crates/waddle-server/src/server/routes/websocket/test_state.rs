//! Test-only WebSocket state construction shared by in-crate and public XEP suites.
//!
//! These helpers intentionally use `expect`: they construct fixed, local test
//! fixtures and cannot report a useful runtime error to their callers.

use super::AuthState;
use super::{ProtocolServices, WebSocketDeps, WebSocketState, XmppServiceDomains};
use crate::auth::Session;
use crate::call_teardown_outbox::CallTeardownOutboxStore;
use crate::call_teardown_outbox::CallTeardownPersistenceSupervisor;
use crate::config::ServerConfig;
use crate::db::{DatabaseConfig, DatabasePool};
use crate::destination::FederationDisabled;
use crate::dnd_projection::DndProjectionStore;
use crate::dnd_reader::PepDndReader;
use crate::inbox::DatabaseInboxStorage;
use crate::ingress::IngressAuthority;
use crate::muc_destroy_completion_outbox::MucDestroyCompletionOutboxStore;
use crate::notification_activity::NotificationActivityStore;
use crate::notification_outbox::NotificationOutboxStore;
use crate::notification_settings_projection::NotificationSettingsProjectionStore;
use crate::pep_feed_bridge::PepFeedBridge;
use crate::profile::ProfileLockMap;
use crate::pubsub::DatabasePubSubStorage;
use crate::push_registrations::DatabasePushRegistrationStore;
use crate::push_service::DatabasePushServiceStore;
use crate::room_effect_outbox::RoomEffectArmSupervisor;
use crate::room_effect_outbox::RoomEffectOutboxStore;
use crate::server::caps_resolution::CapsResolver;
use crate::server::extension_bot_avatar::BotAvatars;
use crate::server::routes::extension_webhooks::ProviderDispatchTracker;
use crate::server::routes::extension_webhooks::ProviderIngressRegistry;
use crate::server::routes::websocket::DmPinStore;
use crate::server::AppState;
use crate::threads::storage::InboxBackedThreadsStorage;
use kameo::actor::Spawn;
use std::sync::Arc;
use tokio::sync::mpsc;
use waddle_extensions::{ExtensionConfig, ExtensionManager};
use waddle_xmpp::commands::CommandRegistry;
use waddle_xmpp::mam::MamStorage;
use waddle_xmpp::muc::room_registry_actor::RoomRegistryActor;
use waddle_xmpp::protocol::StanzaDispatcher;
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::stream_management::InMemorySmSessionRegistry;

/// Optional fixture substitutions for one test websocket state; unset fields
/// take the shared defaults.
#[derive(Default)]
pub(crate) struct TestStateOverrides {
    pub(crate) db_pool: Option<Arc<DatabasePool>>,
    /// Explicit production-backed dependencies for native characterization.
    pub(crate) app_state: Option<Arc<AppState>>,
    #[cfg(feature = "test-support")]
    pub(crate) websocket_admission: Option<crate::test_support::WebSocketAdmissionTestConfig>,
    #[cfg(feature = "test-support")]
    pub(crate) sasl2_test_capability: bool,
    pub(crate) database_pubsub_storage: Option<Arc<DatabasePubSubStorage>>,
    pub(crate) call_sfu: Option<Arc<dyn waddle_sfu::SfuService>>,
    pub(crate) sm_session_registry: Option<Arc<InMemorySmSessionRegistry>>,
    pub(crate) blocking_storage: Option<Arc<dyn waddle_xmpp::xep::xep0191::BlockingStorage>>,
    pub(crate) pending_delivery_storage:
        Option<Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>>,
    pub(crate) ingress: Option<Arc<IngressAuthority>>,
    pub(crate) notification_settings_projection: Option<Arc<NotificationSettingsProjectionStore>>,
    /// Leave the stream-management authority unselected, as on a state that
    /// never ran startup's selection, instead of selecting the durable store
    /// on the fixture's database.
    pub(crate) without_durable_sm: bool,
    /// The S2S snapshot the replica runs, as startup records it when S2S is
    /// enabled. Unset, the state runs with S2S off. Ignored with an explicit
    /// `app_state`, which carries its own.
    pub(crate) s2s_federation: Option<crate::permissions::host_grant::FederationSnapshot>,
    /// The route stanzas for unserved domains are offered to. Unset, S2S is
    /// disabled and the route refuses every stanza.
    pub(crate) remote_route: Option<Arc<dyn crate::destination::RemoteRoute>>,
    /// Extension managers of tenants other than the default one, each served
    /// as that tenant's runtime. A tenant the resolver does not serve is
    /// skipped.
    pub(crate) tenant_extension_managers: Vec<(
        waddle_broker_core::identity::TenantId,
        Arc<ExtensionManager>,
    )>,
    /// Every tenant's extension runtimes, in place of the ones built from
    /// the extension managers.
    pub(crate) extensions: Option<Arc<crate::server::tenant_extensions::TenantExtensions>>,
}

/// Push-service signing secret shared by every test state in this process, so
/// states built over one database agree on it without a fixed key in source.
fn test_push_service_secret() -> &'static [u8] {
    static SECRET: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    SECRET.get_or_init(rand::random)
}

pub(crate) async fn empty_extension_manager() -> Arc<ExtensionManager> {
    Arc::new(
        ExtensionManager::from_config(ExtensionConfig {
            enabled: false,
            cache_dir: std::env::temp_dir()
                .join("waddle-extension-test-cache")
                .display()
                .to_string(),
            modules: Vec::new(),
        })
        .await
        .expect("empty extension manager"),
    )
}

/// The fixture tenant's extension input: the deployment default tenant at
/// `example.com`.
pub(crate) fn default_tenant_extensions_input(
    app_state: &AppState,
) -> crate::server::tenant_extensions::TenantExtensionsInput {
    crate::server::tenant_extensions::TenantExtensionsInput {
        tenant_id: app_state.tenant_resolver.fallback_tenant().tenant_id,
        account_domain: <jid::DomainPart as std::str::FromStr>::from_str("example.com")
            .expect("fixture domain"),
        muc_domain: <jid::DomainPart as std::str::FromStr>::from_str("muc.example.com")
            .expect("fixture MUC domain"),
        extensions_service: "extensions.example.com"
            .parse()
            .expect("fixture extensions service"),
        manifest: None,
        deployment_default: true,
    }
}

/// `extension_manager` as the default tenant's runtime and each of
/// `others` as its tenant's, with their commands registered as production
/// registers them.
async fn tenant_extensions_fixture(
    app_state: &Arc<AppState>,
    extension_manager: Arc<ExtensionManager>,
    others: Vec<(
        waddle_broker_core::identity::TenantId,
        Arc<ExtensionManager>,
    )>,
    pubsub_storage: Arc<dyn waddle_xmpp::pubsub::PubSubStorage>,
) -> crate::server::tenant_extensions::TenantExtensions {
    let default_service: jid::BareJid = "extensions.example.com"
        .parse()
        .expect("fixture extensions service");
    let resolver = &app_state.tenant_resolver;
    let mut tenants = vec![(
        default_tenant_extensions_input(app_state),
        extension_manager,
    )];
    for (tenant_id, manager) in others {
        let input = resolver
            .active_tenants()
            .iter()
            .find(|tenant| tenant.tenant_id == tenant_id)
            .and_then(|tenant| {
                crate::server::tenant_extensions::TenantExtensionsInput::from_resolver(
                    resolver,
                    tenant,
                    &default_service,
                )
            });
        if let Some(input) = input {
            tenants.push((input, manager));
        }
    }
    crate::server::tenant_extensions::TenantExtensions::fixed(
        tenants,
        &crate::server::extension_commands::ServerExtensionCommands {
            pubsub_storage,
            app_state: Arc::clone(app_state),
        },
    )
    .await
}

/// `extension_manager` as the runtime of the default tenant of the built
/// `state`, for a test that swaps the extensions of a state it built.
#[cfg(test)]
pub(crate) async fn default_extensions_for(
    state: &WebSocketState,
    extension_manager: Arc<ExtensionManager>,
) -> Arc<crate::server::tenant_extensions::TenantExtensions> {
    let tenant = state.default_tenant();
    let input = crate::server::tenant_extensions::TenantExtensionsInput {
        tenant_id: tenant.tenant_id().clone(),
        account_domain: tenant.account_domain().clone(),
        muc_domain: tenant.services().muc.parse().expect("fixture MUC domain"),
        extensions_service: tenant
            .services()
            .extensions
            .parse()
            .expect("fixture extensions service"),
        manifest: None,
        deployment_default: true,
    };
    Arc::new(
        crate::server::tenant_extensions::TenantExtensions::fixed(
            vec![(input, extension_manager)],
            &crate::server::extension_commands::ServerExtensionCommands {
                pubsub_storage: Arc::clone(&state.deps.protocol.pubsub_storage),
                app_state: Arc::clone(&state.deps.app_state),
            },
        )
        .await,
    )
}

#[cfg(test)]
pub(crate) async fn create_test_websocket_state_with_extension_manager(
    extension_manager: Arc<ExtensionManager>,
    overrides: TestStateOverrides,
) -> Arc<WebSocketState> {
    create_test_websocket_state_with_ingress_factory(extension_manager, overrides, || {
        std::future::ready(None)
    })
    .await
}

pub(crate) async fn create_test_websocket_state_with_ingress_factory<F, Fut>(
    extension_manager: Arc<ExtensionManager>,
    overrides: TestStateOverrides,
    start_ingress: F,
) -> Arc<WebSocketState>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<Arc<IngressAuthority>>>,
{
    let TestStateOverrides {
        db_pool: db_pool_override,
        app_state: app_state_override,
        #[cfg(feature = "test-support")]
        websocket_admission,
        #[cfg(feature = "test-support")]
        sasl2_test_capability,
        database_pubsub_storage: database_pubsub_storage_override,
        call_sfu,
        sm_session_registry: sm_session_registry_override,
        blocking_storage: blocking_storage_override,
        pending_delivery_storage: pending_delivery_storage_override,
        ingress: ingress_override,
        notification_settings_projection: notification_settings_projection_override,
        without_durable_sm,
        s2s_federation,
        remote_route,
        tenant_extension_managers,
        extensions: extensions_override,
    } = overrides;
    let db_pool = match db_pool_override {
        Some(db_pool) => db_pool,
        None => Arc::new(
            DatabasePool::try_new(DatabaseConfig::default())
                .await
                .expect("db pool"),
        ),
    };

    // The schema baseline builds every table from an empty schema, so it
    // runs before any store constructor creates its own tables.

    let global = db_pool.global();
    let mam_storage: Arc<dyn MamStorage> =
        Arc::new(crate::db::DatabaseMamStorage::new(global.clone()));
    let test_inbox_storage: Arc<dyn waddle_xmpp::inbox::storage::InboxStorage> = Arc::new(
        DatabaseInboxStorage::from_database(db_pool.global().clone())
            .await
            .expect("shared inbox schema"),
    );

    MucDestroyCompletionOutboxStore::try_new(db_pool.global().clone())
        .await
        .expect("MUC destroy completion outbox");

    let server_config = ServerConfig::test_homeserver();
    #[cfg(feature = "test-support")]
    let server_config = {
        let mut server_config = server_config;
        if let Some(keepalive) = websocket_admission
            .as_ref()
            .and_then(|config| config.ws_keepalive)
        {
            server_config.ws_keepalive = keepalive;
        }
        server_config
    };
    let public_websocket_url = url::Url::parse("wss://example.com/ws").expect("test WebSocket URL");
    let shared_pubsub = app_state_override
        .as_ref()
        .map(|state| Arc::clone(&state.pubsub_storage));
    let app_state = match app_state_override {
        Some(state) => {
            assert!(
                Arc::ptr_eq(&state.db_pool, &db_pool),
                "explicit state must share the configured database pool"
            );
            state
        }
        None => {
            let mut state = AppState::new(db_pool);
            #[cfg(feature = "test-support")]
            if let Some(config) = websocket_admission {
                state.websocket_inventory =
                    crate::websocket_transport::IoCustodianInventory::new(config.capacity.get())
                        .expect("test capacity is nonzero");
                state.websocket_admission_test_barriers = config.barriers;
            }
            state.s2s_federation = s2s_federation;
            // Ingress and the tenant runtimes read one inbox, as at startup.
            state.inbox_storage = Arc::clone(&test_inbox_storage);
            // ... and one room registry, whose domain is the fixture's MUC.
            state.room_registry = RoomRegistryActor::spawn(
                RoomRegistryActor::new(
                    "muc.example.com".to_string(),
                    crate::config::test_occupant_id_secret(),
                )
                .with_server_hats(state.server_hats.clone()),
            );
            state.rebind_tenant_runtimes();
            Arc::new(state)
        }
    };
    // Startup always selects the account coordinator; the fixture selects
    // a single-node one on its own database so connections record their
    // bindings and routing reads them as in production, each account's on
    // its tenant's database. A state that already carries a selection keeps
    // it.
    let deployment_bindings = crate::account_bindings::DatabaseAccountBindingStore::open(
        app_state.db_pool.global().clone(),
    )
    .await
    .expect("open the account binding store on the fixture database");
    let account_authority =
        crate::account_coordinator::AccountAuthoritySelection::over_tenant_stores(
            Arc::new(crate::server::tenant_sm::TenantAccountBindings::new(
                &app_state,
                deployment_bindings,
            )),
            true,
        )
        .expect("select the account coordinator on the fixture database");
    app_state.publish_account_authority(account_authority);
    // Startup always selects the durable stream-management store; the
    // fixture selects a single-node one on its own database. A state that
    // already carries a selection keeps it.
    if !without_durable_sm && app_state.durable_sm().is_none() {
        let selection = crate::sm_authority::DurableSmSelection::open(app_state.db_pool.global())
            .await
            .expect("open the durable SM store on the fixture database");
        app_state.publish_durable_sm(selection);
    }
    let mut auth_state_inner = AuthState::new(
        app_state.clone(),
        &server_config,
        &public_websocket_url,
        Some(b"test-encryption-key-32-bytes!!!"),
    );
    // The dispatcher path's bare-JID branch
    // (`OutboundEvent::RouteToConnection`) drops cross-domain
    // bare JIDs without running the headless recipient pass —
    // the production env var defaults `xmpp_domain` to
    // `"localhost"`, but every fixture in this test module uses
    // `@example.com` JIDs. Pin the local domain to match so the
    // headless recipient pass actually fires for offline-bare
    // JID delivery (#229 PR15) under unit-test fixtures.
    auth_state_inner.xmpp_domain = "example.com".to_string();
    // Production derives both from `WADDLE_XMPP_DOMAIN`, so the server's
    // XEP-0115 disco#info queries come from the domain its streams serve. A
    // reply is routed by its `to` (RFC 6120 §10), and one addressed to any
    // other domain never reaches the pending query.
    auth_state_inner.caps_server_domain =
        crate::server::caps_resolution::ServerDomainJid::parse("example.com")
            .expect("fixture XMPP domain");
    let auth_state = Arc::new(auth_state_inner);

    let turn_credential_rate_limit = Arc::new(
        waddle_xmpp::protocol::handlers::session_initiate_rate_limit::TurnCredentialRateLimit::with_defaults(),
    );
    let mut dispatcher = StanzaDispatcher::new();
    waddle_xmpp::protocol::handlers::register_default_handlers(&mut dispatcher);
    waddle_xmpp::protocol::handlers::register_default_message_handlers(&mut dispatcher);
    if let Some(sfu) = call_sfu.as_ref() {
        // Mirror `http.rs`: when an SFU is configured the XEP-0166
        // Jingle + XEP-0215 extdisco handlers are registered on the
        // dispatcher. Without this, `has_iq_handler(NS_JINGLE)` is
        // false and a call IQ never reaches the forward path.
        waddle_xmpp::protocol::handlers::register_call_handlers(
            &mut dispatcher,
            Arc::clone(sfu),
            Arc::clone(&turn_credential_rate_limit),
        );
    }
    let pubsub_storage = match database_pubsub_storage_override {
        Some(storage) => storage,
        None => Arc::new(
            DatabasePubSubStorage::open(Some("sqlite::memory:"))
                .await
                .expect("pubsub storage"),
        ),
    };
    let notification_settings_projection = notification_settings_projection_override
        .unwrap_or_else(|| {
            Arc::new(NotificationSettingsProjectionStore::new(
                pubsub_storage.database(),
            ))
        });
    let dnd_projection = Arc::new(DndProjectionStore::new(pubsub_storage.database()));
    let dnd_reader = Arc::new(PepDndReader::with_system_clock(Arc::clone(&dnd_projection)));
    let notification_activity = Arc::new(
        NotificationActivityStore::try_new(app_state.db_pool.global().clone())
            .await
            .expect("notification activity store"),
    );
    let push_service = Arc::new(
        DatabasePushServiceStore::new_with_secret_key_and_pubsub(
            app_state.db_pool.global().clone(),
            test_push_service_secret(),
            // Mirror `http.rs`: every active tenant's `push.<domain>`.
            crate::push_service::PushServices::of_tenants(
                Arc::clone(&app_state.tenant_resolver),
                crate::push_service::PushTenantIdentity::new(
                    "example.com".parse().expect("fixture domain"),
                    "push.example.com".parse().expect("push service jid"),
                ),
            ),
            pubsub_storage.clone(),
        )
        .await
        .expect("push service"),
    );
    let notification_outbox = Arc::new(
        NotificationOutboxStore::try_new(app_state.db_pool.global().clone())
            .await
            .expect("notification outbox"),
    );
    push_service
        .adopt_notification_ancestry()
        .await
        .expect("canonical notification ancestry");
    let call_teardown_node_identity = waddle_xmpp::ownership::SharedNodeIdentity::new(
        waddle_xmpp::ownership::NodeIdentity::local(),
    );
    let call_teardown_outbox = Arc::new(
        CallTeardownOutboxStore::new_with_node_identity(
            app_state.db_pool.global().clone(),
            call_teardown_node_identity,
        )
        .await
        .expect("call teardown outbox"),
    );
    let call_teardown_persistence = CallTeardownPersistenceSupervisor::new(
        Arc::clone(&call_teardown_outbox),
        tokio::runtime::Handle::current(),
    );
    let room_effect_outbox = Arc::new(
        RoomEffectOutboxStore::try_new(app_state.db_pool.global().clone())
            .await
            .expect("room effect outbox"),
    );
    let room_effect_arm_supervisor = RoomEffectArmSupervisor::new(
        Arc::clone(&room_effect_outbox),
        tokio::runtime::Handle::current(),
    );

    let service_domains = XmppServiceDomains {
        muc: "muc.example.com".to_string(),
        spaces: "spaces.example.com".to_string(),
        upload: "upload.example.com".to_string(),
        extensions: "extensions.example.com".to_string(),
        push: "push.example.com".to_string(),
        community: "community.example.com".to_string(),
        identity_only: false,
    };
    let pubsub_storage = shared_pubsub.unwrap_or(pubsub_storage);
    let extensions = match extensions_override {
        Some(extensions) => extensions,
        None => Arc::new(
            tenant_extensions_fixture(
                &app_state,
                extension_manager,
                tenant_extension_managers,
                Arc::clone(&pubsub_storage),
            )
            .await,
        ),
    };
    // Mirror `http.rs`: the bot hat is server-assigned for every bot JID.
    crate::server::extension_bot::install_bot_hats(
        &app_state.server_hats,
        service_domains.clone(),
        Arc::clone(&extensions),
        Arc::clone(&app_state.tenant_resolver),
    );

    // The default tenant's runtime and the protocol services are one set of
    // objects, as at startup: the registry and the ingress-side stores below
    // are what both read.
    let test_blocking_storage: Arc<dyn waddle_xmpp::xep::xep0191::BlockingStorage> =
        blocking_storage_override
            .unwrap_or_else(|| Arc::new(waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new()));
    let test_pending_storage: Arc<
        dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage,
    > = pending_delivery_storage_override.unwrap_or_else(|| {
        Arc::new(
            waddle_xmpp::pending_delivery::storage::InMemoryPendingDeliveryStorage::with_default_quota(),
        )
    });
    let test_threads_storage: Arc<dyn crate::threads::storage::ThreadsStorage> = Arc::new(
        InboxBackedThreadsStorage::new(Arc::clone(&test_inbox_storage)),
    );
    let test_push_store: Arc<dyn waddle_xmpp::push::PushSubscriptionStore> = Arc::new(
        DatabasePushRegistrationStore::try_new(app_state.db_pool.global().clone())
            .await
            .expect("push registration store"),
    );
    app_state.tenant_runtimes.bind_shared_ingress(
        crate::server::tenant_runtime::SharedIngressStores {
            mam_storage: Arc::clone(&mam_storage),
            pending_delivery_storage: Arc::clone(&test_pending_storage),
            blocking_storage: Arc::clone(&test_blocking_storage),
            threads_storage: Arc::clone(&test_threads_storage),
            push_store: Arc::clone(&test_push_store),
        },
    );

    let state = Arc::new(WebSocketState {
            #[cfg(feature = "test-support")]
            sasl2_test_capability,
            room_listings: Default::default(),
            muji_session_rooms: Default::default(),
            co_hosted: Default::default(),
        tenants: Default::default(),
            deps: WebSocketDeps {
                app_state: Arc::clone(&app_state),
                auth_state,
                default_services: service_domains,
                remote_route: remote_route.unwrap_or_else(|| Arc::new(FederationDisabled)),
                protocol: ProtocolServices {
                    connection_registry: Arc::new(ConnectionRegistry::new()),
                    user_registry: waddle_xmpp::registry::UserRegistryActor::spawn(
                        waddle_xmpp::registry::UserRegistryActor::new(),
                    ),
                    room_registry: app_state.room_registry.clone(),
                    mam_storage,
                    inbox_storage: Arc::clone(&test_inbox_storage),
                    threads_storage: test_threads_storage,
                    blocking_storage: test_blocking_storage,
                    pending_delivery_storage: test_pending_storage,
                    command_registry: {
                        // The XEP-0050 push commands (`register-device`,
                        // `disable-device`) are registered here so the
                        // unit-test harness mirrors what `http.rs` wires
                        // up at boot. Without this, push command IQs would
                        // fall through to the registry's unknown-node
                        // `item-not-found` arm (XEP-0050 §4.4) and shadow
                        // the actual handler behaviour we want to assert.
                        let registry = Arc::new(CommandRegistry::new());
                        crate::push_service::commands::register(
                            &registry,
                            Arc::clone(&push_service),
                        )
                        .await;
                        crate::admin::calls::register(&registry, Arc::clone(&app_state)).await;
                        registry
                    },
                    extensions,
                    bot_avatars: Arc::new(
                        BotAvatars::loopback(),
                    ),
                    dispatcher: Arc::new(dispatcher),
                    direct_unregistered_terminate_rate_limit: Arc::new(
                        waddle_xmpp::protocol::handlers::session_initiate_rate_limit::TerminateRateLimit::with_defaults(),
                    ),
                    muji_pre_dispatch_terminate_rate_limit: Arc::new(
                        waddle_xmpp::protocol::handlers::session_initiate_rate_limit::TerminateRateLimit::with_defaults(),
                    ),
                    muji_pre_dispatch_action_rate_limit: Arc::new(
                        waddle_xmpp::protocol::handlers::session_initiate_rate_limit::MujiActionRateLimit::with_defaults(),
                    ),
                    turn_credential_rate_limit,
                    call_token_refresh_rate_limit: Arc::new(
                        waddle_xmpp::protocol::handlers::session_initiate_rate_limit::TerminateRateLimit::with_defaults(),
                    ),
                    meeting_invitation_rate_limit: Arc::new(
                        waddle_xmpp::protocol::handlers::session_initiate_rate_limit::MeetingInvitationRateLimit::with_defaults(),
                    ),
                    pubsub_storage,
                    push_store: test_push_store,
                    push_service,
                    notification_outbox,
                    call_teardown_outbox,
                    call_teardown_persistence,
                    room_effect_outbox,
                    room_effect_arm_supervisor,
                    call_teardown_executor: None,
                    notification_settings_projection,
                    dnd_projection,
                    dnd_reader,
                    notification_activity,
                    sm_session_registry: {
                        let registry = sm_session_registry_override.unwrap_or_else(|| {
                            Arc::new(InMemorySmSessionRegistry::new().with_persistence(Arc::new(
                                waddle_xmpp::stream_management::persistence::InMemorySmPersistence::new(),
                            )))
                        });
                        // As at startup, the registry's detached readers and
                        // appenders reach the durable sessions through this
                        // attachment.
                        if app_state.durable_sm().is_some() {
                            registry.attach_durable_detached(Arc::new(
                                crate::server::tenant_sm::TenantDurableDetachedRecipients::new(&app_state),
                            ));
                        }
                        registry
                    },
                    // Finish every schema constructor, including push registration,
                    // before invoking the deferred authority factory.
                    ingress: {
                        let ingress = match ingress_override {
                            Some(ingress) => ingress,
                            None => match start_ingress().await {
                                Some(ingress) => ingress,
                                None => Arc::new(IngressAuthority::for_test(app_state.db_pool.global().clone()).await),
                            },
                        };
                        // Production binds the same secret in `create_websocket_state`.
                        ingress.bind_occupant_id_secret(crate::config::test_occupant_id_secret());
                        ingress
                    },
                    closed_ingress: Arc::new(
                        IngressAuthority::closed()
                            .await
                            .expect("closed ingress authority"),
                    ),
                    closed_tenant: app_state
                        .tenant_runtimes
                        .closed()
                        .await
                        .expect("closed tenant runtime"),
                    link_preview_resolves:
                        crate::server::routes::websocket::default_link_preview_resolve_permits(),
                    caps_resolver: Arc::new(
                        CapsResolver::default(),
                    ),
                    profile_locks: Arc::new(ProfileLockMap::new()),
                    profile_publish_tracker: tokio_util::task::TaskTracker::new(),
                    pep_feed_bridge: Arc::new(PepFeedBridge::new()),
                    call_threads: Arc::new(dashmap::DashMap::new()),
                    call_thread_end_locks: Arc::new(dashmap::DashMap::new()),
                    extension_bot_rooms: Default::default(),
                remote_muc_memberships: Arc::new(super::RemoteMucMemberships::default()),
                    pending_local_muc_departures: Arc::new(
                        super::PendingLocalMucDepartures::default(),
                    ),
                    retired_accounts: Arc::new(super::RetiredAccounts::default()),
                    resolver_affiliation_syncs: Arc::new(
                        super::ResolverAffiliationSyncScheduler::default(),
                    ),
                    dm_call_threads: Arc::new(dashmap::DashMap::new()),
                    dm_pin_store: Arc::new(DmPinStore::default()),
                    dm_call_thread_projections: Arc::new(dashmap::DashSet::new()),
                    pending_dm_call_offers: Arc::new(dashmap::DashMap::new()),
                    sfu: call_sfu,
                },
                occupant_id_secret: crate::config::test_occupant_id_secret(),
                link_preview: server_config.link_preview.clone(),
                ws_keepalive: server_config.ws_keepalive,
                shutdown: waddle_ecdysis::GracefulShutdown::new(std::time::Duration::from_secs(1))
                    .handle(),
                provider_ingress: Arc::new(
                    ProviderIngressRegistry::default(),
                ),
                provider_dispatch_tasks:
                    ProviderDispatchTracker::new(),
                inference_stream_tasks: tokio_util::task::TaskTracker::new(),
            },
        });
    // The co-hosted room host holds the state weakly, so it is attached only
    // where a test hosts co-hosted tenants (`websocket_state_with_tenants`);
    // here it would stop tests from taking the state exclusively to adjust it.
    state
}

/// Seed an OIDC-provisioned local account directly into the `users`
/// table, the way the OIDC login flow does. Needed since #1246: a
/// message routed to a local bare JID with no registered account is
/// bounced with `<service-unavailable/>` (RFC 6121 §8.5.1) instead of
/// being persisted, so tests that message an offline recipient must
/// give that recipient an account first.
pub async fn seed_local_account(state: &WebSocketState, localpart: &str) {
    use crate::db::actor::DbExecute;
    // The account is on its own tenant's database (ADR-0022).
    let account: jid::BareJid = format!("{localpart}@example.com")
        .parse()
        .expect("account JID");
    let db = state.db_of(&account);
    let sql = "INSERT OR IGNORE INTO users \
             (jid, username, xmpp_localpart, localpart_key, display_name, avatar_url, primary_email, tenant_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, 'example.com', ?, ?)";
    db.global_actor()
        .ask(DbExecute {
            sql: sql.to_string(),
            params: vec![
                account.to_string().into(),
                localpart.into(),
                localpart.into(),
                localpart.into(),
                "Test User".into(),
                crate::db::Value::NullText,
                crate::db::Value::NullText,
                "2026-01-01T00:00:00Z".into(),
                "2026-01-01T00:00:00Z".into(),
            ],
        })
        .await
        .expect("seed local account");
}

pub async fn create_test_session(state: &WebSocketState, username: &str) -> Session {
    seed_local_account(state, username).await;
    let account: jid::BareJid = format!("{username}@{}", state.deps.auth_state.xmpp_domain)
        .parse()
        .expect("account JID");
    let session = Session::new(&account.to_string(), username, username);
    state
        .sessions_of(&account)
        .create_session(&session)
        .await
        .expect("session");
    session
}

pub async fn register_test_connection(
    state: &WebSocketState,
    jid: &jid::FullJid,
    sender: mpsc::Sender<waddle_xmpp::registry::OutboundStanza>,
) -> waddle_xmpp::registry::LocalConnectionBindingId {
    let owner = state
        .deps
        .protocol
        .connection_registry
        .register(jid.clone(), sender);
    // `register` always inserts, so the entry must be present — fail fast
    // rather than silently skipping the actor mirror, which would leave the
    // actor tree empty and mask a regression as the offline/headless path
    // (Copilot review on PR #1177).
    let entry = state
        .deps
        .protocol
        .connection_registry
        .entry(jid)
        .expect("connection entry must exist immediately after register");
    let registered = crate::server::dual_registration::mirror_register(
        &state.deps.protocol.user_registry,
        jid.clone(),
        entry,
    )
    .await;
    assert!(
        registered,
        "test dual-registration should confirm the resource in the actor tree for {jid}"
    );
    // Routing reads the resource from the account coordinator, where a
    // bound connection publishes it.
    super::test_bindings::sync_test_binding(state, jid).await;
    owner
}

/// Make `manager` the extension runtime of `tenant_id` in the fixed registry
/// of `state`, or remove the tenant's runtime when it is `None`.
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn replace_extension_manager(
    state: &Arc<WebSocketState>,
    tenant_id: &waddle_broker_core::identity::TenantId,
    manager: Option<Arc<ExtensionManager>>,
) {
    let resolver = &state.deps.app_state.tenant_resolver;
    let tenant = resolver
        .active_tenants()
        .into_iter()
        .find(|tenant| tenant.tenant_id == *tenant_id)
        .expect("served tenant");
    let default_service: jid::BareJid = resolver
        .fallback_tenant()
        .service_domains()
        .extensions
        .parse()
        .expect("extensions service");
    let input = crate::server::tenant_extensions::TenantExtensionsInput::from_resolver(
        resolver,
        &tenant,
        &default_service,
    )
    .expect("extensions input");
    state
        .deps
        .protocol
        .extensions
        .replace_fixed_tenant(
            input,
            manager,
            &crate::server::extension_commands::ServerExtensionCommands {
                pubsub_storage: Arc::clone(&state.deps.protocol.pubsub_storage),
                app_state: Arc::clone(&state.deps.app_state),
            },
        )
        .await;
}
