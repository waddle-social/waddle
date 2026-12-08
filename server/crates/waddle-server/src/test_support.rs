//! Minimal public fixtures for this crate's XEP integration suites.
//!
//! The helpers are test-only by construction and use `expect` internally when
//! creating fixed local fixtures; they are never enabled in release images.

#[cfg(feature = "test-support")]
pub(crate) mod call_candidate_effects;
#[cfg(feature = "test-support")]
pub mod ingress_twins;
#[cfg(feature = "test-support")]
pub mod iq_forward;
#[cfg(feature = "test-support")]
pub use waddle_permissions::test_support::{activate_host_grant_marker, spicedb_wire};
#[cfg(feature = "test-support")]
pub mod supervised_io;

use crate::db::DatabasePool;
use crate::ingress::IngressAuthority;
use crate::notification_outbox::NotificationOutboxStore;
use crate::notification_settings_projection::NotificationSettingsProjectionStore;
use crate::pending_delivery::DatabasePendingDeliveryStorage;
use std::sync::Arc;

#[cfg(feature = "test-support")]
use crate::config::LineageConfig;
#[cfg(feature = "test-support")]
use crate::db::Database;
#[cfg(feature = "test-support")]
use crate::ingress_substrate::with_pooled_receipt_commit_ack_lost;
#[cfg(feature = "test-support")]
use crate::ingress_uow::{EffectReceiptRepository, IngressUnitOfWork, IngressUowError};

/// Prepare the legacy observation schema before applying registered migrations.
#[cfg(feature = "test-support")]
pub async fn initialize_room_observations_for_test(
    database: &Database,
) -> Result<(), crate::ingress_uow::ObservationError> {
    crate::ingress_uow::initialize_room_observations(database).await
}

/// Exercise the production SM store selection and attachment path.
#[cfg(feature = "test-support")]
pub async fn attach_sm_startup(
    selection: &crate::server::ResolvedXmppDatabaseUrl,
    global: &Database,
) -> anyhow::Result<Arc<dyn waddle_xmpp::stream_management::persistence::SmPersistenceStorage>> {
    crate::server::attach_sm_startup_for_test(selection, global).await
}

/// Exercise the production pending-delivery store selection and attachment path.
#[cfg(feature = "test-support")]
pub async fn attach_pending_startup(
    selection: &crate::server::ResolvedXmppDatabaseUrl,
    global: &Database,
) -> anyhow::Result<DatabasePendingDeliveryStorage> {
    crate::server::attach_pending_startup_for_test(selection, global).await
}

/// Exercise production ingress authority selection without starting HTTP.
#[cfg(feature = "test-support")]
pub async fn create_ingress_authority_at_startup(
    config: &crate::config::IngressConfig,
    pool: &DatabasePool,
    lineage: &LineageConfig,
) -> Result<IngressAuthority, crate::ingress::IngressStartupError> {
    crate::server::create_ingress_authority_for_test(config, pool, lineage).await
}

pub use crate::server::routes::websocket::muc_invites::{
    claim_invite, list_invites, record_invite_at, InviteStorageError, OutstandingInvite,
    RecordOutcome,
};
/// Run the statements the ingress projection writes for one link-preview
/// media reference, in order, against `database` as the effect settlement
/// does at acceptance time `at`.
///
/// # Errors
/// Returns the first statement the database refuses.
#[cfg(feature = "test-support")]
pub async fn apply_link_preview_media_ref(
    database: &Database,
    mutation: &waddle_xmpp::ingress::LinkPreviewMediaRefMutation,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), crate::db::DatabaseError> {
    let connection = database.guard().await?;
    for query in crate::server::routes::interpret::preview_plan::mutation_write(mutation, at) {
        connection.execute(&query.sql, query.params).await?;
    }
    Ok(())
}

/// The production source a room actor hydrates its durable audience from:
/// the channel and parent Space membership the permission store holds.
pub use crate::server::durable_membership::PermissionDurableMembershipSource;
/// The production provider webhook router, so suites can deliver signed
/// webhooks addressed to a tenant's host.
pub use crate::server::routes::extension_webhooks::router as provider_webhook_router;
/// The production `/ws` RFC 7395 router, so suites can serve a test state
/// over a real loopback WebSocket and drive the live connection loop.
pub use crate::server::routes::websocket::router;
pub use crate::server::routes::websocket::s2s_accounts::WebSocketLocalAccounts;
pub use crate::server::routes::websocket::s2s_delivery::WebSocketLocalDelivery;
pub use crate::server::routes::websocket::s2s_rooms::RoomCarrier;
pub use crate::server::routes::websocket::test_bindings::sync_registry_bindings;
pub use crate::server::routes::websocket::test_state::{
    create_test_session, register_test_connection, seed_local_account,
};
use crate::server::routes::websocket::test_state::{
    create_test_websocket_state_with_ingress_factory, empty_extension_manager, TestStateOverrides,
};
pub use crate::server::routes::websocket::WebSocketState;

/// Build the default in-memory WebSocket state the in-crate suites use
/// (SQLite in memory, single-node registries, the test ingress authority).
///
/// # Panics
/// Panics if database schema or WebSocket fixture construction fails.
pub async fn websocket_state() -> Arc<WebSocketState> {
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides::default(),
        || std::future::ready(None),
    )
    .await
}

/// An in-process WebSocket fixture wired to the same strict Jingle binding
/// manager as production, with the owning tenant's baseline DB services
/// installed before dispatchers are built. Provider I/O is supplied by the
/// integration suite's LiveKit test adapter; no deployment secrets are read.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_durable_calls(
    descriptor: crate::call_binding::ProviderDescriptor,
    provider: Arc<waddle_sfu::TenantSfu>,
    manifest: &crate::server::tenancy_bootstrap::TenantManifestSpec,
    secrets_dir: Option<std::path::PathBuf>,
) -> (
    Arc<WebSocketState>,
    crate::db::Database,
    Arc<crate::call_binding_runtime::CallBindingManager>,
) {
    let database = crate::db::Database::in_memory("global")
        .await
        .expect("fixture DB");
    websocket_state_with_durable_calls_on_database(
        descriptor,
        provider,
        manifest,
        secrets_dir,
        database,
        std::time::Duration::from_secs(60),
    )
    .await
}

/// The same strict binding fixture over an explicitly opened tenant database.
/// This allows a cold manager/router/dispatcher restart with a new database
/// owner thread and a caller-selected drain deadline, without global env edits.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_durable_calls_on_database(
    descriptor: crate::call_binding::ProviderDescriptor,
    provider: Arc<waddle_sfu::TenantSfu>,
    manifest: &crate::server::tenancy_bootstrap::TenantManifestSpec,
    secrets_dir: Option<std::path::PathBuf>,
    database: crate::db::Database,
    drain_max: std::time::Duration,
) -> (
    Arc<WebSocketState>,
    crate::db::Database,
    Arc<crate::call_binding_runtime::CallBindingManager>,
) {
    websocket_state_with_durable_calls_across_tenants(
        descriptor,
        provider,
        manifest,
        secrets_dir,
        database,
        drain_max,
        &[],
    )
    .await
}

/// The strict call fixture with a separately owned database for each added
/// tenant. This exercises the same tenant ownership resolution as deployment.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_durable_calls_across_tenants(
    descriptor: crate::call_binding::ProviderDescriptor,
    provider: Arc<waddle_sfu::TenantSfu>,
    manifest: &crate::server::tenancy_bootstrap::TenantManifestSpec,
    secrets_dir: Option<std::path::PathBuf>,
    database: crate::db::Database,
    drain_max: std::time::Duration,
    others: &[(
        crate::server::tenancy_bootstrap::TenantManifestSpec,
        crate::db::Database,
    )],
) -> (
    Arc<WebSocketState>,
    crate::db::Database,
    Arc<crate::call_binding_runtime::CallBindingManager>,
) {
    use crate::server::tenant_routing::{ResolvedTenant, TenantHostResolver};
    use crate::server::tenant_services::TenantServices;
    use waddle_broker_core::identity::TenantId;
    use waddle_xmpp::ownership::{NodeIdentity, SharedNodeIdentity};

    let db_pool = Arc::new(DatabasePool::from_database(database));
    let mut app_state = crate::server::AppState::new(Arc::clone(&db_pool));
    let tenant_id = TenantId::parse("example.com").expect("fixture tenant");
    let domain: jid::DomainPart = tenant_id.as_str().parse().expect("fixture domain");
    let fallback = ResolvedTenant::from_static_defaults(
        tenant_id.clone(),
        "https://example.com",
        &url::Url::parse("wss://example.com/ws").expect("fixture URL"),
        domain.clone(),
        "muc.example.com".parse().expect("fixture MUC domain"),
        "spaces.example.com".parse().expect("fixture Spaces JID"),
        crate::server::tenant_admins::TenantAdmins::none(&domain),
    )
    .expect("fixture fallback tenant");
    let manifests: Vec<_> = std::iter::once(manifest.clone())
        .chain(others.iter().map(|(manifest, _)| manifest.clone()))
        .collect();
    app_state.tenant_resolver = Arc::new(
        TenantHostResolver::multi_tenant_in(
            fallback,
            &manifests,
            crate::server::tenant_sfu::TenantSfuEnvironment::new(secrets_dir),
        )
        .expect("fixture manifest"),
    );
    // Match the in-process connection domain, including the MUC registry's
    // configured domain, rather than the AppState constructor's localhost.
    app_state.muc_domain = "muc.example.com".parse().expect("fixture MUC domain");
    app_state.spaces_jid = "spaces.example.com".parse().expect("fixture Spaces JID");
    use kameo::actor::Spawn;
    app_state.room_registry = waddle_xmpp::muc::room_registry_actor::RoomRegistryActor::spawn(
        waddle_xmpp::muc::room_registry_actor::RoomRegistryActor::new(
            app_state.muc_domain.to_string(),
            app_state.occupant_id_secret.clone(),
        )
        .with_server_hats(app_state.server_hats.clone()),
    );
    app_state.rebind_tenant_runtimes();
    let services = TenantServices::from_database(
        db_pool.global().clone(),
        SharedNodeIdentity::new(NodeIdentity::local()),
    )
    .expect("tenant baseline services");
    let binding_database = services.db.global().clone();
    app_state
        .serve_tenant_services(&tenant_id, services, &|address| {
            app_state.served_tenant_of(address)
        })
        .await
        .expect("serve fixture tenant");
    for (manifest, database) in others {
        let tenant_id = TenantId::parse(&manifest.tenant_id).expect("fixture tenant");
        let services = TenantServices::from_database(
            database.clone(),
            SharedNodeIdentity::new(NodeIdentity::local()),
        )
        .expect("tenant baseline services");
        app_state
            .serve_tenant_services(&tenant_id, services, &|address| {
                app_state.served_tenant_of(address)
            })
            .await
            .expect("serve additional fixture tenant");
    }
    let app_state = Arc::new(app_state);
    let provider_router = Arc::new(waddle_sfu::SfuRouter::new(
        (*provider).clone(),
        Arc::clone(&app_state.tenant_resolver) as Arc<dyn waddle_sfu::DedicatedSfus>,
    ));
    let manager = crate::call_binding_runtime::install_call_binding_manager_for_test(
        &app_state,
        Arc::clone(&provider_router),
        Some((descriptor, provider)),
        drain_max,
    )
    .await
    .expect("fixture binding manager");
    let state = create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            db_pool: Some(db_pool),
            app_state: Some(app_state),
            call_sfu: Some(provider_router as Arc<dyn waddle_sfu::SfuService>),
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await;
    (state, binding_database, manager)
}

/// Exercise the production owning-tenant admission and publication seams for
/// a pre-authorized participant. This deliberately bypasses the current
/// single-domain Jingle signaling gate; it does not relax the production
/// gate or simulate a provider join.
#[cfg(feature = "test-support")]
pub async fn publish_authorized_call_participant(
    state: &WebSocketState,
    call: &waddle_sfu::CallId,
    identity: &waddle_sfu::Identity,
    generation: waddle_xmpp_core::OccupancySessionGeneration,
) -> crate::call_binding::CallBinding {
    let manager = state
        .deps
        .app_state
        .call_binding_manager()
        .expect("fixture manager");
    let identities = std::slice::from_ref(identity);
    let subjects = manager
        .audit_subjects(
            call,
            identities,
            Some(generation),
            &state.deps.occupant_id_secret,
        )
        .expect("resolve participant's home and owning tenant");
    let starter = crate::audit_trail::AuditActor::Participant(
        subjects
            .first()
            .expect("resolved participant")
            .subject
            .clone(),
    );
    let binding = manager
        .admit_for_participants(call, true, identities, &starter)
        .await
        .expect("admit authorized fixture participant");
    manager
        .publish_for_participants(call, binding.id, identities, &subjects, |_| Some(()))
        .await
        .expect("publish fixture admission")
        .expect("current binding");
    binding
}

/// Accept a provider observation through the production tenant manager after
/// a test prepared an authorized participant. No DB or audit-store writes
/// are performed directly by the fixture.
#[cfg(feature = "test-support")]
pub async fn accept_call_participant_observation(
    state: &WebSocketState,
    binding: &crate::call_binding::CallBinding,
    identity: &waddle_sfu::Identity,
    observed: &waddle_sfu::ObservedCallSids,
    departure: Option<crate::audit_trail::ParticipantLeaveReason>,
) -> crate::audit_trail::ParticipantObservation {
    let manager = state
        .deps
        .app_state
        .call_binding_manager()
        .expect("fixture manager");
    match departure {
        None => {
            manager
                .observe_participant_joined(binding, identity, observed)
                .await
        }
        Some(reason) => {
            manager
                .observe_participant_left(binding, identity, observed, reason)
                .await
        }
    }
    .expect("accept fixture media observation")
}

/// Start real call maintenance for an in-process WebSocket fixture, including
/// the same notification path that production startup binds to the manager.
#[cfg(feature = "test-support")]
pub fn spawn_durable_call_maintenance(
    state: &Arc<WebSocketState>,
    manager: &Arc<crate::call_binding_runtime::CallBindingManager>,
) -> tokio_util::sync::CancellationToken {
    state.deps.app_state.bind_notifications(state);
    let stop = tokio_util::sync::CancellationToken::new();
    crate::call_binding_runtime::CallBindingManager::spawn(
        manager,
        stop.clone(),
        Arc::new(std::collections::HashSet::new()),
    );
    stop
}

/// Mount the real LiveKit webhook route in a manager-enabled fixture.
#[cfg(feature = "test-support")]
pub fn livekit_webhook_router(state: Arc<WebSocketState>) -> axum::Router {
    crate::server::routes::livekit_webhook::router(state)
}

/// Access the owning tenant's room registry in an explicit claim fixture.
#[cfg(feature = "test-support")]
pub fn call_fixture_room_registry(
    state: &WebSocketState,
    room: &jid::BareJid,
) -> kameo::actor::ActorRef<waddle_xmpp::muc::room_registry_actor::RoomRegistryActor> {
    state.room_registry_of(room)
}

/// Drain bound teardown work at an explicit time so ownership deferral
/// tests can advance to the next due claim without a wall-clock sleep.
#[cfg(feature = "test-support")]
pub async fn drain_bound_call_teardown_at(
    state: &WebSocketState,
    store: &crate::call_teardown_outbox::CallTeardownOutboxStore,
    now_ms: i64,
) -> Result<(), crate::call_teardown_outbox::CallTeardownOutboxError> {
    crate::call_teardown_outbox::drain_store_at(state, store, 16, now_ms)
        .await
        .map(|_| ())
}

#[cfg(feature = "test-support")]
pub async fn drain_terminal_muji_at_admission(
    state: &WebSocketState,
    call_id: &waddle_sfu::CallId,
) -> Result<(), crate::call_teardown_outbox::CallTeardownOutboxError> {
    crate::call_teardown_outbox::drain_terminal_muji_for_call(state, call_id).await
}

/// Build the production push display-name resolver over a test server's state.
pub fn published_push_display_name_resolver(
    state: &Arc<WebSocketState>,
) -> impl crate::notification_outbox::PushDisplayNameResolver {
    crate::push_display_names::PublishedPushDisplayNameResolver::new(state)
}

/// [`websocket_state`] whose stream-management session registry keeps its
/// sessions and their ingress custody in `persistence`, which the caller
/// keeps to seed and read them.
///
/// # Panics
/// Panics if database schema or WebSocket fixture construction fails.
pub async fn websocket_state_with_sm_persistence(
    persistence: Arc<dyn waddle_xmpp::stream_management::persistence::SmPersistenceStorage>,
) -> Arc<WebSocketState> {
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            sm_session_registry: Some(Arc::new(
                waddle_xmpp::stream_management::InMemorySmSessionRegistry::new()
                    .with_persistence(persistence),
            )),
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await
}

/// Run one pass of the recovery of ingress custody whose stream-management
/// session is gone, as the session janitor does: a payload the store takes
/// is handed to the recipient's offline store. Returns whether every
/// candidate was settled.
#[cfg(feature = "test-support")]
pub async fn run_ingress_custody_sweep(state: &WebSocketState) -> bool {
    let mut cursor = None;
    crate::server::session_janitors::run_ingress_custody_sweep(state, &mut cursor).await
}

/// The default in-memory WebSocket state of a replica that runs the S2S
/// snapshot `config`, as startup records it when S2S is enabled: decisions
/// about remote principals read its admission policy and trusted-home list.
///
/// # Panics
/// Panics if database schema or WebSocket fixture construction fails.
#[cfg(feature = "test-support")]
pub async fn websocket_state_running_s2s(
    config: &crate::s2s::config::S2sConfig,
) -> Arc<WebSocketState> {
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            s2s_federation: Some(crate::permissions::host_grant::FederationSnapshot::of(
                config,
            )),
            ..Default::default()
        },
        || std::future::ready(None),
    )
    .await
}

/// Have `router` host the rooms of `state` for remote occupants, with their
/// seats in `seats`, as startup does for a replica with S2S enabled: the
/// router hands what remote principals ask of the MUC service to the
/// state's rooms, a room's stanza for a remote occupant leaves through the
/// router, and decisions that name a seated remote occupant read the
/// evidence its seat was admitted under.
#[cfg(feature = "test-support")]
pub fn host_rooms_for_remote_occupants(
    state: &Arc<WebSocketState>,
    router: &crate::s2s::route::S2sRouter,
    seats: crate::db::Database,
) {
    crate::server::routes::websocket::s2s_rooms::host_rooms(state, router, seats);
}

/// `actor` deciding issuance of the privileged relations as startup makes a
/// replica's permission actor decide it, for the served domain of `xmpp`
/// and the trusted homes of `s2s` (ADR-0020 D8). It is the function startup
/// calls, so a case that writes through the result shows what a serving
/// replica refuses.
#[cfg(feature = "test-support")]
pub fn permission_actor_as_startup_builds(
    actor: crate::permissions::PermissionActor,
    xmpp: &crate::server::XmppConfig,
    s2s: Option<&crate::s2s::config::S2sConfig>,
) -> crate::permissions::PermissionActor {
    crate::server::with_replica_privileged_issuance(actor, xmpp, s2s, None)
}

/// Wait until the Spaces host attached to `router` has decided every
/// publication it took, so that a case reads what left for subscribers at
/// other servers after its last publication.
#[cfg(feature = "test-support")]
pub async fn spaces_publications_settled(router: &crate::s2s::route::S2sRouter) {
    router.spaces_publications_settled().await;
}

/// Process one publication through the Spaces host against a live test router.
#[cfg(feature = "test-support")]
pub async fn notify_space_publication(
    state: &WebSocketState,
    router: &crate::s2s::route::S2sRouter,
    publication: &crate::s2s::route::SpacePublication,
) -> usize {
    crate::server::routes::websocket::s2s_spaces::notify_remote_subscribers(
        state,
        router,
        publication,
    )
    .await
}

/// Have admin commands run against the application state of `state`
/// notify the subscribers of what they take out of a node, as startup
/// binds it once the WebSocket state exists. The state is held weakly, so
/// call it once nothing needs the state unshared any more.
#[cfg(feature = "test-support")]
pub fn bind_admin_notifications(state: &Arc<WebSocketState>) {
    state.deps.app_state.bind_notifications(state);
}

/// Hold the next subscription of the remote `account` to the Space `node`
/// just after its record committed and before its ban is read again, so a
/// suite can write a ban there as a concurrent request would.
#[cfg(feature = "test-support")]
pub fn hold_space_subscription_after_record(
    node: &str,
    account: jid::BareJid,
) -> Arc<SpaceSubscriptionGate> {
    crate::server::routes::websocket::s2s_spaces::subscription_gates::hold_after_record(
        node, account,
    )
}

#[cfg(feature = "test-support")]
pub use crate::server::routes::websocket::s2s_spaces::subscription_gates::SubscriptionGate as SpaceSubscriptionGate;

/// Have `router` serve the Spaces of `state` to remote principals, as
/// startup does for a replica with S2S enabled: the router hands what
/// remote principals ask of the Spaces PubSub service to the state's
/// Spaces, and takes their event notifications for subscribers at other
/// servers. The state's remote route must be `router` for those
/// notifications to leave.
#[cfg(feature = "test-support")]
pub fn host_spaces_for_remote_principals(
    state: &Arc<WebSocketState>,
    router: &crate::s2s::route::S2sRouter,
) {
    crate::server::routes::websocket::s2s_spaces::host_spaces(state, router);
}

/// Let the state's notification outbox publish to the Push Services of other
/// servers through `router` as startup does (XEP-0357 §5). The state's remote
/// route must be `router`.
#[cfg(feature = "test-support")]
pub fn host_remote_push_services(
    state: &Arc<WebSocketState>,
    router: &crate::s2s::route::S2sRouter,
) {
    crate::server::routes::websocket::s2s_push::host_remote_push(state, router);
}

/// Start the production remote deletion worker on an S2S test router.
#[cfg(feature = "test-support")]
pub fn spawn_remote_space_deletion_worker(
    state: &Arc<WebSocketState>,
    router: crate::s2s::route::S2sRouter,
    stop: tokio_util::sync::CancellationToken,
) {
    crate::server::space_deletion_delivery::spawn_remote_for_test(state, router, stop);
}

/// [`host_rooms_for_remote_occupants`] for a replica whose requests for
/// rooms another replica holds are carried by `carrier`, in place of the
/// cluster's room claims and relay.
#[cfg(feature = "test-support")]
pub fn host_rooms_for_remote_occupants_carrying(
    state: &Arc<WebSocketState>,
    router: &crate::s2s::route::S2sRouter,
    seats: crate::db::Database,
    carrier: Arc<dyn RoomCarrier>,
) {
    crate::server::routes::websocket::s2s_rooms::host_rooms_carrying(
        state,
        router,
        seats,
        Some(carrier),
    );
}

/// The occupants told that a remote joiner left when its seat, given on a
/// standing its stream does not honour, was undone: of those the room
/// seats now (`seated`), every one but the joiner, those the room answered
/// the joiner with (`present`) and those that hold the joiner's nickname
/// now (`nick_holders`).
#[cfg(feature = "test-support")]
pub fn undone_join_recipients(
    seated: Vec<jid::FullJid>,
    present: &std::collections::HashSet<jid::FullJid>,
    joiner: &jid::FullJid,
    nick_holders: &[jid::FullJid],
) -> Vec<jid::FullJid> {
    crate::server::routes::websocket::handlers::presence::undone_join_recipients(
        seated,
        present,
        joiner,
        nick_holders,
    )
}

/// The most entries each table of a replica's XEP-0353 call state (its
/// pending offers and its active calls) holds before its oldest are pruned.
#[cfg(feature = "test-support")]
pub fn dm_call_state_capacity() -> usize {
    crate::server::routes::interpret::dm_call_state_capacity()
}

/// Record in `state`'s call state an active XEP-0353 call under `key`,
/// which `initiator` proposed and the other peer accepted, whose call
/// thread the peers in `projected` have projected into their inboxes: the
/// state a replica holds once a `proceed` was accepted.
#[cfg(feature = "test-support")]
pub fn seed_active_dm_call(
    state: &WebSocketState,
    key: waddle_xmpp::ingress::DmCallThreadKey,
    initiator: jid::BareJid,
    projected: &[jid::BareJid],
) {
    let protocol = &state.deps.protocol;
    for owner in projected {
        protocol
            .dm_call_thread_projections
            .insert((owner.clone(), key.clone()));
    }
    protocol.dm_call_threads.insert(
        key.clone(),
        crate::server::routes::websocket::ActiveCallThread {
            anchor_origin_id: String::new(),
            initiator,
            media: waddle_xmpp::xep::CallThreadMedia::audio_only(),
            started: chrono::Utc::now(),
            thread_id: key.sid.0,
        },
    );
}

/// Make the account `localpart` of the state's domain an owner of the
/// deployment in the legacy permission store: the standing that lets an
/// account create a room no channel backs.
///
/// # Panics
/// Panics if the relationship cannot be written.
#[cfg(feature = "test-support")]
pub async fn make_deployment_owner(state: &WebSocketState, localpart: &str) {
    let account = [localpart, "@", state.deps.auth_state.xmpp_domain.as_str()].concat();
    make_server_owner(state, &account).await;
}

/// Make the account `account` (a bare JID of any tenant `state` hosts) an
/// owner of the deployment's server object, as owner seeding does for a
/// tenant's configured owners.
///
/// # Panics
/// Panics if the relationship cannot be written.
#[cfg(feature = "test-support")]
pub async fn make_server_owner(state: &WebSocketState, account: &str) {
    use crate::permissions::{Object, ObjectType, Relation, Subject, Tuple, WriteTuple};
    state
        .deps
        .app_state
        .permission_actor
        .ask(WriteTuple {
            tuple: Tuple::new(
                Object::new(
                    ObjectType::Server,
                    crate::server::bootstrap_membership::DEPLOYMENT_SERVER_ID,
                ),
                Relation::new("owner"),
                Subject::user(account),
            ),
        })
        .await
        .expect("deployment owner relationship");
}

/// The session store of the tenant `account` is at: HTTP/OIDC, SCRAM and
/// OAuth sessions are on the database of the account's tenant (ADR-0022).
pub fn account_sessions(
    state: &WebSocketState,
    account: &jid::BareJid,
) -> crate::auth::SessionManager {
    state.sessions_of(account)
}

/// The database holding the accounts of the tenant `account` is at.
pub fn account_db(state: &WebSocketState, account: &jid::BareJid) -> Arc<crate::db::DatabasePool> {
    state.db_of(account)
}

/// Run the startup reconciliation of local accounts against `state`'s
/// database, with the domains `state` serves, as a node does before it
/// serves: account keys are backfilled and roster items naming nobody are
/// pruned, while contacts at domains the deployment does not serve stay.
///
/// # Errors
/// Returns the reconciliation's error as text.
pub async fn reconcile_local_accounts(state: &WebSocketState) -> Result<(), String> {
    let hosted: Vec<crate::destination::ServedDomains> =
        crate::server::routes::websocket::tenancy::hosted_tenants(
            &state.deps.app_state,
            state.deps.auth_state.xmpp_domain.as_str(),
            &state.deps.default_services,
        )
        .iter()
        .filter_map(|tenant| tenant.served_domains().cloned())
        .collect();
    // Each served tenant's accounts are on its own database (ADR-0022).
    for (_, db) in state.deps.app_state.served_account_dbs() {
        crate::auth::directory::reconcile_local_accounts(db.global_actor(), &hosted)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Every resource the account coordinator of `state` still binds for
/// `account`, with no presence filter: what the routes read as the
/// account's connected resources. A connection that ended is listed until
/// the coordinator has unbound it.
pub async fn account_resources(
    state: &WebSocketState,
    account: &jid::BareJid,
) -> Vec<jid::FullJid> {
    crate::server::routes::websocket::handlers::account_reads::resources(state, account).await
}

/// The default in-memory WebSocket state whose app state runs the S2S
/// snapshot of `config`, as a replica with S2S enabled does
/// (`AppState::s2s_federation`), so that the account side of S2S traffic
/// decides admission, and the client paths treat remote contacts, as in
/// production.
///
/// # Panics
/// Panics if database schema or WebSocket fixture construction fails.
pub async fn websocket_state_with_federation(
    config: &crate::s2s::config::S2sConfig,
) -> Arc<WebSocketState> {
    let db_pool = Arc::new(
        DatabasePool::try_new(crate::db::DatabaseConfig::default())
            .await
            .expect("db pool"),
    );
    let mut app_state = crate::server::AppState::new(Arc::clone(&db_pool));
    app_state.s2s_federation = Some(crate::permissions::host_grant::FederationSnapshot::of(
        config,
    ));
    app_state.rebind_tenant_runtimes();
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            db_pool: Some(db_pool),
            app_state: Some(Arc::new(app_state)),
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await
}

/// The default in-memory WebSocket state of a multi-tenant server: its
/// default tenant is the fixture's `example.com` (MUC service
/// `muc.example.com`), and `manifests` are the tenant manifests it loaded
/// from `WADDLE_TENANTS_DIR`. S2S is off.
///
/// # Panics
/// Panics if a manifest is invalid or the fixture cannot be built.
pub async fn websocket_state_with_tenants(
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
) -> Arc<WebSocketState> {
    websocket_state_with_tenants_and_route(manifests, None).await
}

/// [`websocket_state_with_tenants`] whose remote route is `route`, which
/// every stanza for a domain no tenant of the process serves is offered to.
/// `None` leaves S2S off.
///
/// # Panics
/// Panics if a manifest is invalid or the fixture cannot be built.
pub async fn websocket_state_with_tenants_and_route(
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
    route: Option<Arc<dyn crate::destination::RemoteRoute>>,
) -> Arc<WebSocketState> {
    multi_tenant_websocket_state(manifests, route, None, None, Vec::new()).await
}

/// [`websocket_state_with_tenants`] for a replica that runs the S2S
/// snapshot `config`, as [`websocket_state_running_s2s`] does for a single
/// tenant: decisions about remote principals read its admission policy and
/// trusted-home list.
///
/// # Panics
/// Panics if a manifest is invalid or the fixture cannot be built.
pub async fn websocket_state_with_tenants_running_s2s(
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
    config: &crate::s2s::config::S2sConfig,
) -> Arc<WebSocketState> {
    multi_tenant_websocket_state(
        manifests,
        None,
        Some(crate::permissions::host_grant::FederationSnapshot::of(
            config,
        )),
        None,
        Vec::new(),
    )
    .await
}

/// [`websocket_state_with_tenants`] whose remote route is the production S2S
/// router over the process's tenants, running the snapshot `config`, with
/// the account side attached: no transport is attached, so only
/// co-hosted tenants are reachable, through the router's loopback.
///
/// # Panics
/// Panics if a manifest is invalid or the fixture cannot be built.
pub async fn websocket_state_with_tenants_running_router(
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
    config: Arc<crate::s2s::config::S2sConfig>,
) -> (Arc<WebSocketState>, crate::s2s::route::S2sRouter) {
    let (state, router) = multi_tenant_websocket_state_with(
        manifests,
        None,
        Some(crate::permissions::host_grant::FederationSnapshot::of(
            &config,
        )),
        None,
        Vec::new(),
        None,
        Some(config),
    )
    .await;
    (state, router.expect("a routed state has its router"))
}

/// [`websocket_state_with_tenants`] whose extension manager is
/// `extension_manager`, for suites that exercise which tenant's rooms an
/// observer of that manager sees.
///
/// # Panics
/// Panics if a manifest is invalid or the fixture cannot be built.
pub async fn websocket_state_with_tenants_and_extension_manager(
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
    extension_manager: Arc<waddle_extensions::ExtensionManager>,
) -> Arc<WebSocketState> {
    multi_tenant_websocket_state(manifests, None, None, Some(extension_manager), Vec::new()).await
}

/// [`websocket_state_with_tenants`] whose default tenant runs
/// `default_manager` and each listed tenant runs its own manager, for
/// suites that check one tenant's extensions never serve another.
///
/// # Panics
/// Panics if a manifest is invalid or the fixture cannot be built.
pub async fn websocket_state_with_tenant_extension_managers(
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
    default_manager: Arc<waddle_extensions::ExtensionManager>,
    tenants: Vec<(
        waddle_broker_core::identity::TenantId,
        Arc<waddle_extensions::ExtensionManager>,
    )>,
) -> Arc<WebSocketState> {
    multi_tenant_websocket_state(manifests, None, None, Some(default_manager), tenants).await
}

/// The PubSub storage an extension command or host call of the tenant
/// `tenant_id` acts on, `None` for a tenant this process does not serve.
#[must_use]
pub fn extension_pubsub_storage(
    state: &WebSocketState,
    tenant_id: &waddle_broker_core::identity::TenantId,
) -> Option<Arc<dyn waddle_xmpp::pubsub::PubSubStorage>> {
    crate::server::tenant_background::pubsub_storage_for_tenant(
        &state.deps.app_state,
        tenant_id,
        &state.deps.protocol.pubsub_storage,
    )
}

/// The room observers the dispatcher hands a message of `room` to: those of
/// the extension manager that select the room and belong to the tenant that
/// hosts it.
#[must_use]
pub fn room_observation_subscriptions(
    state: &WebSocketState,
    room: &jid::BareJid,
) -> Vec<waddle_extensions::RoomObservationSubscription> {
    crate::room_observation::room_observation_subscriptions(state, room)
}

/// [`websocket_state_with_tenants`] whose tenants run exactly the extension
/// runtimes of `extensions`. The default tenant is `example.com`.
///
/// # Panics
/// Panics if a manifest is invalid or the fixture cannot be built.
pub async fn websocket_state_with_tenants_and_extensions(
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
    extensions: Arc<crate::server::tenant_extensions::TenantExtensions>,
) -> Arc<WebSocketState> {
    multi_tenant_websocket_state_with(
        manifests,
        None,
        None,
        None,
        Vec::new(),
        Some(extensions),
        None,
    )
    .await
    .0
}

/// Handle `iq` as sent by the session bound as `bound`, an account of the
/// tenant its domain names, and return the replies written synchronously.
///
/// # Panics
/// Panics if the fixture node does not admit the frame.
pub async fn dispatch_bound_iq(
    state: &WebSocketState,
    bound: &jid::FullJid,
    iq: xmpp_parsers::iq::Iq,
) -> Vec<String> {
    use crate::server::routes::websocket::WsConnState;
    let localpart = bound.node().map_or("", |node| node.as_str()).to_owned();
    let (sender, _receiver) = tokio::sync::mpsc::channel(8);
    let mut conn =
        WsConnState::new_for_connection_ref(waddle_xmpp::ownership::ConnectionRef::fresh(
            waddle_xmpp::ownership::NodeLeaseIdentity::local_process(),
        ));
    conn.phase = waddle_xmpp::protocol::ConnectionPhase::ready(bound.clone(), false);
    conn.authenticated_session = Some(crate::auth::Session::new(
        bound.to_bare().as_str(),
        &localpart,
        &localpart,
    ));
    conn.registry_owner = Some(register_test_connection(state, bound, sender).await);
    let frame = String::from(&minidom::Element::from(iq));
    let lifecycle = crate::node_lifecycle::NodeLifecycle::new();
    let permit = lifecycle.admit().expect("serving permit");
    let stop = state.deps.shutdown.stop_token();
    crate::server::routes::websocket::handle_xmpp_frame_with_admission(
        &frame,
        bound.domain().as_str(),
        state,
        &mut conn,
        &permit,
        &stop,
    )
    .await
    .into_serialized_frames()
}

/// Bound synthetic connection preserving its connection registry ownership and
/// MUC occupancy generation across production frame-handler calls. Unlike
/// `dispatch_bound_iq`, this can join a room and act on the same occupant.
#[cfg(feature = "test-support")]
pub struct DurableCallTestConnection {
    state: Arc<WebSocketState>,
    bound: jid::FullJid,
    conn: crate::server::routes::websocket::WsConnState,
    lifecycle: crate::node_lifecycle::NodeLifecycle,
    _receiver: tokio::sync::mpsc::Receiver<waddle_xmpp::registry::OutboundStanza>,
}

#[cfg(feature = "test-support")]
impl DurableCallTestConnection {
    pub async fn bind(state: Arc<WebSocketState>, bound: jid::FullJid) -> Self {
        use crate::server::routes::websocket::WsConnState;
        let (sender, receiver) = tokio::sync::mpsc::channel(64);
        let mut conn =
            WsConnState::new_for_connection_ref(waddle_xmpp::ownership::ConnectionRef::fresh(
                waddle_xmpp::ownership::NodeLeaseIdentity::local_process(),
            ));
        conn.phase = waddle_xmpp::protocol::ConnectionPhase::ready(bound.clone(), false);
        let localpart = bound.node().map_or("", |node| node.as_str());
        conn.authenticated_session = Some(crate::auth::Session::new(
            bound.to_bare().as_str(),
            localpart,
            localpart,
        ));
        conn.registry_owner = Some(register_test_connection(&state, &bound, sender).await);
        Self {
            state,
            bound,
            conn,
            lifecycle: crate::node_lifecycle::NodeLifecycle::new(),
            _receiver: receiver,
        }
    }

    pub async fn dispatch(&mut self, element: minidom::Element) -> Vec<String> {
        let permit = self.lifecycle.admit().expect("serving permit");
        let stop = self.state.deps.shutdown.stop_token();
        crate::server::routes::websocket::handle_xmpp_frame_with_admission(
            &String::from(&element),
            self.bound.domain().as_str(),
            &self.state,
            &mut self.conn,
            &permit,
            &stop,
        )
        .await
        .into_serialized_frames()
    }
}

/// The replies the pre-interpreter message path answers `message`, sent by
/// the session bound as `bound`, with; `None` when the message passes on to
/// the interpreter.
pub async fn early_message_replies(
    state: &WebSocketState,
    bound: &jid::FullJid,
    mut message: xmpp_parsers::message::Message,
) -> Option<Vec<String>> {
    let deps = crate::server::routes::websocket::interpret_loop::build_interpret_deps(state, None);
    let frames = crate::server::routes::websocket::handlers::message::dispatch_early_message(
        &mut message,
        bound,
        &deps,
    )
    .await?;
    Some(
        frames
            .into_iter()
            .map(|stanza| {
                let element = match stanza {
                    waddle_xmpp::Stanza::Message(message) => minidom::Element::from(message),
                    waddle_xmpp::Stanza::Presence(presence) => presence.into(),
                    waddle_xmpp::Stanza::Iq(iq) => (*iq).into(),
                };
                String::from(&element)
            })
            .collect(),
    )
}

/// What the room-bound extension route node `node` of the extensions
/// service `owner` is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionRouteRoomVerdict {
    /// Not bound to a room: PubSub's own rules decide.
    NotRoomBound,
    /// Bound to a room that serves it nothing.
    Denied,
    /// Bound to this room.
    Room(jid::BareJid),
}

/// The room behind the node `node` of the extensions service `owner`, as
/// every PubSub path decides it.
pub async fn extension_route_room_verdict(
    state: &WebSocketState,
    owner: &jid::BareJid,
    node: &str,
) -> ExtensionRouteRoomVerdict {
    use crate::server::routes::websocket::handlers::iq::{
        extension_route_room, ExtensionRouteRoom,
    };
    match extension_route_room(state, owner, node).await {
        ExtensionRouteRoom::NotRoomBound => ExtensionRouteRoomVerdict::NotRoomBound,
        ExtensionRouteRoom::Denied => ExtensionRouteRoomVerdict::Denied,
        ExtensionRouteRoom::Room { room_jid, .. } => ExtensionRouteRoomVerdict::Room(room_jid),
    }
}

async fn multi_tenant_websocket_state(
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
    route: Option<Arc<dyn crate::destination::RemoteRoute>>,
    s2s_federation: Option<crate::permissions::host_grant::FederationSnapshot>,
    extension_manager: Option<Arc<waddle_extensions::ExtensionManager>>,
    tenant_extension_managers: Vec<(
        waddle_broker_core::identity::TenantId,
        Arc<waddle_extensions::ExtensionManager>,
    )>,
) -> Arc<WebSocketState> {
    multi_tenant_websocket_state_with(
        manifests,
        route,
        s2s_federation,
        extension_manager,
        tenant_extension_managers,
        None,
        None,
    )
    .await
    .0
}

async fn multi_tenant_websocket_state_with(
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
    route: Option<Arc<dyn crate::destination::RemoteRoute>>,
    s2s_federation: Option<crate::permissions::host_grant::FederationSnapshot>,
    extension_manager: Option<Arc<waddle_extensions::ExtensionManager>>,
    tenant_extension_managers: Vec<(
        waddle_broker_core::identity::TenantId,
        Arc<waddle_extensions::ExtensionManager>,
    )>,
    extensions: Option<Arc<crate::server::tenant_extensions::TenantExtensions>>,
    routed: Option<Arc<crate::s2s::config::S2sConfig>>,
) -> (Arc<WebSocketState>, Option<crate::s2s::route::S2sRouter>) {
    use std::str::FromStr;
    let db_pool = Arc::new(
        DatabasePool::try_new(crate::db::DatabaseConfig::default())
            .await
            .expect("db pool"),
    );
    let mut app_state = crate::server::AppState::new(Arc::clone(&db_pool));
    app_state.s2s_federation = s2s_federation;
    // The tenant runtimes read the inbox the ingress writes, on the
    // fixture's database, as at startup; the in-memory default would leave
    // a path that resolves a tenant's inbox reading an empty one.
    app_state.inbox_storage = Arc::new(
        crate::inbox::DatabaseInboxStorage::from_database(db_pool.global().clone())
            .await
            .expect("shared inbox schema"),
    );
    let fallback = crate::server::tenant_routing::ResolvedTenant::from_static_defaults(
        waddle_broker_core::identity::TenantId::parse("example.com").expect("tenant id"),
        "http://example.com",
        &url::Url::parse("ws://example.com/ws").expect("ws url"),
        jid::DomainPart::from_str("example.com").expect("domain"),
        jid::DomainPart::from_str("muc.example.com").expect("muc domain"),
        jid::BareJid::from_str("spaces.example.com").expect("spaces jid"),
        crate::server::tenant_admins::TenantAdmins::none(
            &jid::DomainPart::from_str("example.com").expect("domain"),
        ),
    )
    .expect("fallback tenant");
    app_state.tenant_resolver = Arc::new(
        crate::server::tenant_routing::TenantHostResolver::multi_tenant(fallback, manifests)
            .expect("tenant manifests"),
    );
    // A routed state's remote route is the production S2S router over the
    // process's tenants, so another tenant's accounts are reached through
    // its in-process loopback.
    let router = routed.map(|config| {
        let global = db_pool.global().clone();
        crate::s2s::route::S2sRouter::new(crate::s2s::route::RouterOptions {
            config,
            served: crate::server::tenant_routing::served_tenants_of_resolver(Arc::clone(
                &app_state.tenant_resolver,
            )),
            correlations: Arc::new(crate::s2s::route::SqlIqCorrelations::new(global.clone())),
            rooms: Arc::new(crate::s2s::route::SqlRemoteRoomStore::new(global)),
            limits: crate::s2s::route::RouterLimits::default(),
            stop: None,
        })
    });
    let route = match &router {
        Some(router) => Some(Arc::new(router.clone()) as Arc<dyn crate::destination::RemoteRoute>),
        None => route,
    };
    // Every tenant of the manifests runs its own runtime, as the startup
    // reconciliation binds one for each served tenant.
    app_state.rebind_tenant_runtimes();
    let extension_manager = match extension_manager {
        Some(manager) => manager,
        None => empty_extension_manager().await,
    };
    let state = create_test_websocket_state_with_ingress_factory(
        extension_manager,
        TestStateOverrides {
            db_pool: Some(db_pool),
            app_state: Some(Arc::new(app_state)),
            remote_route: route,
            tenant_extension_managers,
            extensions,
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await;
    crate::server::routes::websocket::co_hosted::CoHosted::attach(&state);
    if let Some(router) = &router {
        router.attach_local(Arc::new(
            crate::server::routes::websocket::s2s_delivery::WebSocketLocalDelivery::new(&state),
        ));
        router.attach_accounts(Arc::new(
            crate::server::routes::websocket::s2s_accounts::WebSocketLocalAccounts::new(&state),
        ));
    }
    (state, router)
}

/// Run one timed notification outbox janitor sweep over `state`, as the
/// session janitor does: candidates expand into outbox jobs and due jobs
/// publish through the Push Services they name.
pub async fn run_notification_outbox_sweep(state: &WebSocketState) {
    crate::server::session_janitors::run_notification_outbox_sweep(
        state,
        64,
        30,
        64,
        &mut Default::default(),
        &mut crate::notification_outbox::UnansweredCallScan::default(),
    )
    .await;
}

/// Reload the tenants `state` serves from `manifests`, as a change to the
/// tenants directory does: the next stanza is handled against the new set,
/// while connections already open keep the tenant they were upgraded for.
///
/// # Panics
/// Panics if a manifest is invalid.
pub fn reload_tenants(
    state: &WebSocketState,
    manifests: &[crate::server::tenancy_bootstrap::TenantManifestSpec],
) {
    let resolver = &state.deps.app_state.tenant_resolver;
    let table = resolver.build_table(manifests).expect("tenant manifests");
    resolver.replace_table(table);
}

/// [`websocket_state_with_federation`] whose PubSub service is the
/// database-backed store a deployment runs (`DatabasePubSubStorage`, on an
/// in-memory database of its own) rather than the in-memory one the
/// default test state uses: it keeps one subscription for an account,
/// under its bare JID, whichever of its addresses subscribes, as the
/// Spaces host relies on.
///
/// # Panics
/// Panics if database schema or WebSocket fixture construction fails.
pub async fn websocket_state_with_federation_and_database_pubsub(
    config: &crate::s2s::config::S2sConfig,
) -> Arc<WebSocketState> {
    let db_pool = Arc::new(
        DatabasePool::try_new(crate::db::DatabaseConfig::default())
            .await
            .expect("db pool"),
    );
    let pubsub = Arc::new(
        crate::pubsub::DatabasePubSubStorage::open(Some("sqlite::memory:"))
            .await
            .expect("pubsub storage"),
    );
    let mut app_state = crate::server::AppState::new(Arc::clone(&db_pool));
    app_state.s2s_federation = Some(crate::permissions::host_grant::FederationSnapshot::of(
        config,
    ));
    app_state.pubsub_storage = pubsub.clone();
    // The MUC and Spaces services the state's service domains name, which
    // admin commands address as startup has them address them: the default
    // tenant's scope serves the rooms at `app_state.muc_domain` only.
    app_state.muc_domain = "muc.example.com".parse().expect("the MUC service domain");
    app_state.spaces_jid = "spaces.example.com"
        .parse()
        .expect("the Spaces service JID");
    app_state.rebind_tenant_runtimes();
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            db_pool: Some(db_pool),
            app_state: Some(Arc::new(app_state)),
            database_pubsub_storage: Some(pubsub),
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await
}

/// The default in-memory WebSocket state whose app state names the Spaces
/// service the test state's Spaces handlers serve (`spaces.example.com`),
/// so that the code reading the app state's service (a join's Space parent
/// repair) reads the nodes those handlers write.
///
/// # Panics
/// Panics if database schema or WebSocket fixture construction fails.
pub async fn websocket_state_with_test_spaces_service() -> Arc<WebSocketState> {
    let db_pool = Arc::new(
        DatabasePool::try_new(crate::db::DatabaseConfig::default())
            .await
            .expect("db pool"),
    );
    let mut app_state = crate::server::AppState::new(Arc::clone(&db_pool));
    app_state.spaces_jid = "spaces.example.com"
        .parse()
        .expect("test Spaces service parses as BareJid");
    app_state.rebind_tenant_runtimes();
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            db_pool: Some(db_pool),
            app_state: Some(Arc::new(app_state)),
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await
}

/// The default in-memory WebSocket state with `extension_manager` in place
/// of the empty one, for suites that serve extension routes.
///
/// # Panics
/// Panics if database schema or WebSocket fixture construction fails.
pub async fn websocket_state_with_extension_manager(
    extension_manager: Arc<waddle_extensions::ExtensionManager>,
) -> Arc<WebSocketState> {
    create_test_websocket_state_with_ingress_factory(
        extension_manager,
        TestStateOverrides::default(),
        || std::future::ready(None),
    )
    .await
}

/// Pause each receipt continuation attempt for a canonical message.
#[cfg(feature = "test-support")]
pub fn receipt_custody_probe(
    authority: &IngressAuthority,
    message: waddle_xmpp::ingress::MessageKey,
    lose_ack: bool,
) -> Arc<crate::ingress::ReceiptCustodyProbe> {
    authority.receipt_custody_test_probe(message, lose_ack)
}

/// Bind the same node fatal-fence token that production startup supplies.
#[cfg(feature = "test-support")]
pub fn bind_receipt_custody_fatal_fence(authority: &IngressAuthority, state: &WebSocketState) {
    authority
        .bind_receipt_fatal_fence(state.deps.app_state.node_lifecycle.fatal_fence_token())
        .expect("bind test receipt fatal fence");
}

/// Override the bounded receipt continuation capacity in a test fixture.
#[cfg(feature = "test-support")]
pub fn receipt_custody_capacity(authority: &IngressAuthority, batches: usize, receipts: usize) {
    authority.receipt_custody_test_capacity(batches, receipts);
}

/// Build the real ingress executor without its owner-side GC task. The
/// existing database and lineage must already be prepared by the fixture.
#[cfg(feature = "test-support")]
pub fn quiescent_pinned_receipt_ingress(
    database: Database,
    lineage: LineageConfig,
) -> IngressAuthority {
    IngressAuthority::for_pinned_receipt_test(database, lineage)
}

/// The hand-off `uow` raises for the notification outbox once a call
/// candidate commits, for tests that observe when it fires.
#[cfg(feature = "test-support")]
pub fn notification_outbox_wake_for_test(uow: &IngressUnitOfWork) -> Arc<tokio::sync::Notify> {
    uow.notification_outbox_wake()
}

/// Attach an existing notification candidate through the normal owner path.
#[cfg(feature = "test-support")]
pub async fn attach_notification_candidate_lineage_for_test(
    uow: &IngressUnitOfWork,
    message: waddle_xmpp::ingress::MessageKey,
    effect: &waddle_xmpp::ingress::IngressEffectKey,
    candidate: &crate::notification_outbox::NotificationCandidate,
) -> Result<(), IngressUowError> {
    let mut transaction = uow.begin().await?;
    NotificationOutboxStore::attach_candidate_lineage(
        transaction.transaction_mut(),
        message,
        effect,
        candidate,
    )
    .await?;
    transaction.commit().await
}

/// Check notification custody for a late parent reusing an already marked pending row.
#[cfg(feature = "test-support")]
pub async fn attach_existing_pending_notification_for_test(
    uow: &IngressUnitOfWork,
    message: waddle_xmpp::ingress::MessageKey,
    intent: &waddle_xmpp::ingress::IngressEffectIntent,
    row: &waddle_xmpp::pending_delivery::PendingRow,
) -> Result<bool, IngressUowError> {
    use crate::ingress_uow::{CanonicalMessageRepository, RecoveryReceiptRepository};

    let mut transaction = uow.begin().await?;
    if !CanonicalMessageRepository::lock(&mut transaction, message).await? {
        return Err(IngressUowError::EffectIntentMessageMissing);
    }
    let envelope = CanonicalMessageRepository::load_envelope(&mut transaction, message)
        .await?
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    let reusable = RecoveryReceiptRepository::attach_existing_pending_notification(
        &mut transaction,
        message,
        intent,
        &envelope,
        row,
    )
    .await?;
    transaction.commit().await?;
    Ok(reusable)
}

/// Build a test-only WebSocket fixture that advertises and dispatches the
/// dark SASL2 OAuthBearer path. This fixture does not assert TLS termination
/// or prove that a request arrived without early data.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_sasl2() -> Arc<WebSocketState> {
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            sasl2_test_capability: true,
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await
}

/// [`websocket_state_with_sasl2`]. Every fixture selects the durable
/// stream-management authority on its database, as startup does, so the
/// dark SASL2 handshake processes XEP-0198 inline resume and XEP-0386
/// Bind 2.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_sasl2_and_durable_sm() -> Arc<WebSocketState> {
    websocket_state_with_sasl2().await
}

/// [`websocket_state_with_sasl2`] on a state that never selected a
/// stream-management authority.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_sasl2_without_durable_sm() -> Arc<WebSocketState> {
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            sasl2_test_capability: true,
            without_durable_sm: true,
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await
}

/// Resolve store URL provenance with the same normalization used by startup.
#[cfg(feature = "test-support")]
pub fn resolve_xmpp_database_url_for_test(
    explicit: Option<&str>,
    global: Option<&str>,
) -> crate::server::ResolvedXmppDatabaseUrl {
    crate::server::resolve_xmpp_database_url_values(explicit, global)
}

/// Opaque test handle for the production inbox startup result and its lineage.
#[cfg(feature = "test-support")]
pub struct InboxStartupForTest(crate::server::InboxStartup);

#[cfg(feature = "test-support")]
impl InboxStartupForTest {
    pub fn storage(&self) -> Arc<crate::inbox::DatabaseInboxStorage> {
        Arc::clone(self.0.storage())
    }

    pub async fn register_lineage(&self, state: &crate::server::AppState) -> anyhow::Result<()> {
        crate::server::register_inbox_lineage(state, &self.0).await
    }
}

/// Exercise the production inbox startup factory with a supplied database.
#[cfg(feature = "test-support")]
pub async fn create_inbox_startup_for_test(
    selection: &crate::server::ResolvedXmppDatabaseUrl,
    global: &Database,
) -> anyhow::Result<InboxStartupForTest> {
    crate::server::create_ingress_inbox_storage(selection, global)
        .await
        .map(InboxStartupForTest)
}

/// Read-only observations of a verified attachment with one slot per lane.
#[cfg(feature = "test-support")]
pub struct VerifiedAttachmentObservations {
    pub has_control_plane_pool: bool,
    pub has_control_system_execute: bool,
    pub control_plane_identity: Option<(String, String, String)>,
    pub second_control_plane_blocked: bool,
    pub main_available_while_control_plane_busy: bool,
    pub control_plane_available_while_main_busy: bool,
    pub second_main_blocked: bool,
    pub second_ingress_blocked: bool,
}

/// Run the raw writer of a handle without physical attestation against a
/// disposable relation-guard candidate. That writer takes the epoch row
/// lock and installs the epoch proof but never the schema prelock, so the
/// candidate must reject its guarded write. An attested handle selects the
/// typed ingress entry by itself; this names the unattested begin directly
/// so the candidate's refusal is observed on any handle.
#[cfg(feature = "test-support")]
pub async fn legacy_ingress_candidate_write(
    database: &Database,
    key: uuid::Uuid,
) -> Result<(), IngressUowError> {
    let mut transaction = crate::ingress_substrate::begin_unattested_raw_writer(database).await?;
    transaction
        .execute(
            "INSERT INTO ingress_messages (message_key, digest_version, digest) VALUES (?::uuid, 1, ?)",
            crate::db_params![key.to_string(), vec![34_u8; 32]],
        )
        .await?;
    transaction.commit().await?;
    Ok(())
}

/// Record one canonical direct-effect receipt and scheduler descendant through
/// the same physically attested UoW transaction. An optional barrier exposes
/// only the backend PID and keeps that repository transaction open for an
/// owner-transition lock-order test.
#[cfg(feature = "test-support")]
pub async fn attested_uow_receipt_and_descendant_write(
    database: &Database,
    lineage: LineageConfig,
    key: waddle_xmpp::ingress::MessageKey,
    digest: waddle_xmpp::ingress::SemanticDigest,
    intent: waddle_xmpp::ingress::IngressEffectIntent,
    descendant: uuid::Uuid,
    barrier: Option<(
        tokio::sync::oneshot::Sender<i32>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
) -> Result<waddle_xmpp::ingress::ProtocolEpoch, IngressUowError> {
    use crate::ingress_uow::{
        CanonicalMessageRepository, EffectDescendantRepository, EffectIntentRepository,
    };

    let unit_of_work = IngressUnitOfWork::open(database.clone(), lineage)?;
    let mut transaction = unit_of_work.begin().await?;
    let epoch = transaction.protocol_epoch();
    CanonicalMessageRepository::record_message(&mut transaction, key, &digest, None).await?;
    EffectIntentRepository::reconcile(&mut transaction, key, std::slice::from_ref(&intent), false)
        .await?;
    let receipt = crate::ingress::receipt_key(&intent)?;
    EffectReceiptRepository::record_receipt(
        &mut transaction,
        key,
        receipt.kind,
        &receipt.semantic_identity_hash,
    )
    .await?;
    EffectDescendantRepository::attach(&mut transaction, key, &intent.semantic_key(), descendant)
        .await?;

    if let Some((ready, release)) = barrier {
        let mut rows = transaction
            .transaction_mut()
            .query("SELECT pg_catalog.pg_backend_pid()", ())
            .await?;
        let pid = rows
            .next()
            .await?
            .ok_or(IngressUowError::EpochProofMissing)?
            .get::<i32>(0)?;
        drop(rows);
        let _ = ready.send(pid);
        let _ = release.await;
    }

    transaction.commit().await?;
    Ok(epoch)
}

/// Simulate a lost successful COMMIT acknowledgement while retaining the
/// actual commit, then exercise the pooled receipt path's exact-key readback.
#[cfg(feature = "test-support")]
pub async fn attested_pooled_receipt_write_after_lost_ack(
    database: &Database,
    key: waddle_xmpp::ingress::MessageKey,
    kind: crate::ingress_substrate::EffectReceiptKind,
    hash: &[u8; 32],
) -> Result<(), IngressUowError> {
    with_pooled_receipt_commit_ack_lost(async {
        EffectReceiptRepository::record_receipt_pooled(database, key, kind, hash).await
    })
    .await
}

/// Overrides for production WebSocket admission in in-process tests.
#[cfg(feature = "test-support")]
pub struct WebSocketAdmissionTestConfig {
    pub capacity: crate::config::MaxWebSocketConnections,
    pub barriers: crate::websocket_transport::AdmissionTestBarriers,
    /// `None` keeps the test server's default keepalive policy.
    pub ws_keepalive: Option<waddle_xmpp::protocol::KeepaliveConfig>,
}

#[cfg(feature = "test-support")]
pub async fn websocket_state_with_admission(
    config: WebSocketAdmissionTestConfig,
) -> Arc<WebSocketState> {
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            websocket_admission: Some(config),
            ..Default::default()
        },
        || std::future::ready(None),
    )
    .await
}

/// Build a minimal WebSocket state over a caller-owned database pool and ingress authority.
///
/// The ingress authority must come from [`crate::ingress::IngressAuthority::try_new`] when a test
/// drives recovery through `trigger_maintenance`, because it owns the maintenance task.
pub async fn websocket_state_with_ingress(
    db_pool: Arc<DatabasePool>,
    ingress: Arc<IngressAuthority>,
) -> Arc<WebSocketState> {
    build_websocket_state_with_ingress(db_pool, move || std::future::ready(Some(ingress))).await
}

/// Build a WebSocket state over a caller-owned PostgreSQL pool and ingress
/// authority whose authorization is wired as a PostgreSQL deployment's: the
/// permission actor is fenced by the global database's host-grant store,
/// the actor and the state's host-grant gate share one enrolled set, and the
/// WebSocket routes use the app state's room registry, whose room actors
/// take the members-only binding of managed rooms. The host-grant gate is
/// bound to the ingress authority's attachment gate, so a suite attaches the
/// surfaces and acceptance together (through `attach_host_grants`, the
/// gate's verifier, or `host_grants.attach`, which reaches the same gate),
/// and a re-verification of that gate closes them together. The app state
/// names the WebSocket test state's MUC and Spaces services, so the admin
/// commands a suite registers act on the rooms and Spaces its clients see.
///
/// The enrolled set is loaded in the background; a suite that enrolls a
/// scope after building the state calls `host_grants.enrolled().refresh()`
/// instead of waiting for the next refresh interval.
///
/// # Panics
/// Panics if the pool is not PostgreSQL, or if fixture construction fails.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_host_grant_fence(
    db_pool: Arc<DatabasePool>,
    ingress: Arc<IngressAuthority>,
) -> Arc<WebSocketState> {
    host_grant_fence_state(db_pool, ingress, None, None, &[]).await
}

/// [`websocket_state_with_host_grant_fence`] for a deployment that also serves
/// the tenants `tenants` (account domains such as `other.example.com`, whose
/// MUC and Spaces services are `muc.` and `spaces.` of the domain), beside its
/// default tenant `example.com`. The permission actor and the app state share
/// one tenant resolver, so the actor resolves each tenant's channels and
/// Spaces to that tenant's own room addresses.
///
/// # Panics
/// Panics if the pool is not PostgreSQL, or if fixture construction fails.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_host_grant_fence_and_tenants(
    db_pool: Arc<DatabasePool>,
    ingress: Arc<IngressAuthority>,
    tenants: &[&str],
) -> Arc<WebSocketState> {
    host_grant_fence_state(db_pool, ingress, None, None, tenants).await
}

/// [`websocket_state_with_host_grant_fence`] for a replica that runs the
/// S2S snapshot `config`, as startup records it when S2S is enabled.
///
/// # Panics
/// Panics if the pool is not PostgreSQL, or if fixture construction fails.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_host_grant_fence_running_s2s(
    db_pool: Arc<DatabasePool>,
    ingress: Arc<IngressAuthority>,
    config: &crate::s2s::config::S2sConfig,
) -> Arc<WebSocketState> {
    host_grant_fence_state(
        db_pool,
        ingress,
        Some(crate::permissions::host_grant::FederationSnapshot::of(
            config,
        )),
        None,
        &[],
    )
    .await
}

/// A federating test replica using the supplied permission backend under
/// the same canonical scope guard as its ingress and room registry.
#[cfg(feature = "test-support")]
pub async fn websocket_state_with_host_grant_fence_and_backend(
    db_pool: Arc<DatabasePool>,
    ingress: Arc<IngressAuthority>,
    config: &crate::s2s::config::S2sConfig,
    backend: crate::permissions::PermissionActor,
) -> Arc<WebSocketState> {
    host_grant_fence_state(
        db_pool,
        ingress,
        Some(crate::permissions::host_grant::FederationSnapshot::of(
            config,
        )),
        Some(backend),
        &[],
    )
    .await
}

/// The tenants of a host-grant fence fixture: the default tenant
/// `example.com` (`muc.example.com`, `spaces.example.com`), which the
/// WebSocket test state names, and the tenants `tenants` besides. A permission
/// actor fenced by a host-grant store needs it
/// ([`crate::permissions::PermissionActor::with_tenant_resolver`]) to resolve
/// a tenant's channels and Spaces to the addresses scopes enroll.
///
/// # Panics
/// Panics if a tenant is not a valid domain.
#[cfg(feature = "test-support")]
pub fn host_grant_tenant_resolver(
    tenants: &[&str],
) -> Arc<crate::server::tenant_routing::TenantHostResolver> {
    Arc::new(fence_tenant_resolver(tenants))
}

#[cfg(feature = "test-support")]
fn fence_tenant_resolver(tenants: &[&str]) -> crate::server::tenant_routing::TenantHostResolver {
    use crate::server::tenant_routing::{ResolvedTenant, TenantHostResolver};
    let fallback = ResolvedTenant::from_static_defaults(
        waddle_broker_core::identity::TenantId::parse("example.com").expect("default tenant id"),
        "http://example.com",
        &"ws://example.com/ws"
            .parse()
            .expect("default WebSocket URL"),
        "example.com".parse().expect("default account domain"),
        "muc.example.com".parse().expect("default MUC domain"),
        "spaces.example.com"
            .parse()
            .expect("default Spaces service"),
        crate::server::tenant_admins::TenantAdmins::none(
            &"example.com".parse().expect("default account domain"),
        ),
    )
    .expect("default tenant");
    if tenants.is_empty() {
        return TenantHostResolver::single_tenant(fallback);
    }
    let manifests: Vec<crate::server::tenancy_bootstrap::TenantManifestSpec> = tenants
        .iter()
        .map(|tenant| {
            serde_json::from_value(serde_json::json!({
                "tenantId": tenant,
                "admins": [format!("owner@{tenant}")],
            }))
            .expect("tenant manifest")
        })
        .collect();
    TenantHostResolver::multi_tenant(fallback, &manifests).expect("tenant resolver")
}

#[cfg(feature = "test-support")]
async fn host_grant_fence_state(
    db_pool: Arc<DatabasePool>,
    ingress: Arc<IngressAuthority>,
    s2s_federation: Option<crate::permissions::host_grant::FederationSnapshot>,
    permission_backend: Option<crate::permissions::PermissionActor>,
    tenants: &[&str],
) -> Arc<WebSocketState> {
    use crate::permissions::host_grant::{EnrolledScopes, HostGrantGate, HostGrantStore};
    use kameo::actor::Spawn;
    let database = db_pool.global().clone();
    let store =
        HostGrantStore::open(database.clone()).expect("the host-grant fence needs PostgreSQL");
    let enrolled = EnrolledScopes::watch(store.clone());
    let resolver = host_grant_tenant_resolver(tenants);
    let permission_actor = crate::permissions::PermissionActor::spawn(
        permission_backend
            .unwrap_or_else(|| {
                crate::permissions::PermissionActor::new_for_tests(Arc::new(database.clone()))
            })
            .with_tenant_resolver(Arc::clone(&resolver))
            .with_host_grant_authority(store.clone(), enrolled.clone()),
    );
    let host_grants = HostGrantGate::with_enrolled_scopes(store, enrolled);
    // The surfaces decide managed rooms with the attachment the ingress
    // authority's attachment gate holds, the one acceptance uses, as a
    // replica's startup binds them.
    assert!(
        host_grants.bind_attachment(ingress.host_grant_gate()),
        "a fresh host-grant gate binds the ingress authority's attachment gate"
    );
    let mut app_state = crate::server::AppState::new(Arc::clone(&db_pool));
    // The admin commands read the app state's services; they are the
    // WebSocket test state's own.
    app_state.muc_domain = "muc.example.com"
        .parse()
        .expect("test MUC domain parses as DomainPart");
    app_state.spaces_jid = "spaces.example.com"
        .parse()
        .expect("test Spaces service parses as BareJid");
    let membership: Arc<dyn waddle_xmpp::muc::affiliation::DurableMembershipSource> = Arc::new(
        crate::server::durable_membership::PermissionDurableMembershipSource::new(
            permission_actor.clone(),
        )
        .with_host_grants(host_grants.clone()),
    );
    app_state.room_registry = waddle_xmpp::muc::room_registry_actor::RoomRegistryActor::spawn(
        waddle_xmpp::muc::room_registry_actor::RoomRegistryActor::new(
            "muc.example.com".to_string(),
            crate::config::test_occupant_id_secret(),
        )
        .with_server_hats(app_state.server_hats.clone())
        .with_membership_source(membership),
    );
    app_state.permission_actor = permission_actor;
    app_state.tenant_resolver = resolver;
    app_state.host_grants = host_grants;
    app_state.s2s_federation = s2s_federation;
    let pubsub = Arc::new(
        crate::pubsub::DatabasePubSubStorage::open(Some(database.database_url()))
            .await
            .expect("PubSub storage in the host-grant database"),
    );
    app_state.pubsub_storage = pubsub.clone();
    let pending_delivery_storage = Arc::new(
        DatabasePendingDeliveryStorage::from_database(
            database.clone(),
            waddle_xmpp::pending_delivery::QuotaPolicy::Unlimited,
        )
        .await
        .expect("database-backed pending delivery test storage"),
    );
    let notification_settings_projection =
        Arc::new(NotificationSettingsProjectionStore::new(database.clone()));
    NotificationOutboxStore::try_new(database)
        .await
        .expect("notification outbox test schema");
    app_state.rebind_tenant_runtimes();
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            db_pool: Some(db_pool),
            app_state: Some(Arc::new(app_state)),
            database_pubsub_storage: Some(pubsub),
            pending_delivery_storage: Some(pending_delivery_storage),
            notification_settings_projection: Some(notification_settings_projection),
            ..Default::default()
        },
        move || std::future::ready(Some(ingress)),
    )
    .await
}

/// Broadcast a room's own message (a system message from the room's bare
/// JID) the way the call-thread and pin surfaces do: archived, then routed
/// to the room's seated occupants that may receive it. `Some` with the
/// assigned stanza ID when it was archived.
#[cfg(feature = "test-support")]
pub async fn broadcast_room_system_message(
    state: &WebSocketState,
    room: jid::BareJid,
    message: xmpp_parsers::message::Message,
) -> Option<String> {
    let deps = crate::server::routes::websocket::interpret_loop::build_interpret_deps(state, None);
    crate::server::routes::interpret::broadcast_room_system_message(&deps, room, Box::new(message))
        .await
}

/// Sweep one managed room now, as the revocation fence's sweep does when
/// this replica installs a new generation of the room's scope: occupants the
/// grants no longer admit are removed and affiliations the room actor
/// mirrors above the recorded ones are lowered. `true` when the room is in
/// line with its grants or this state holds no actor for it.
#[cfg(feature = "test-support")]
pub async fn sweep_host_grant_room(state: &WebSocketState, room: &jid::BareJid) -> bool {
    crate::server::host_grant_revocation::sweep_room_for_test(state, room).await
}

/// Hold the configuration lock of `room` in this process until the permit
/// is dropped, as an administration request of the room holds it from
/// before it records a change until the room actor has applied it.
#[cfg(feature = "test-support")]
pub async fn hold_room_config_lock(room: &jid::BareJid) -> tokio::sync::OwnedSemaphorePermit {
    crate::admin::channels::acquire_room_config_lock(room).await
}

/// Whether `requester` may still read `room`, decided again after a
/// protected read: `None` for a room no enrolled host-grant scope manages.
#[cfg(feature = "test-support")]
pub async fn host_grant_read_still_admitted(
    state: &WebSocketState,
    room: &jid::BareJid,
    requester: Option<&jid::BareJid>,
) -> Option<bool> {
    crate::server::routes::websocket::handlers::presence::host_grant_read_still_admitted(
        state, room, requester,
    )
    .await
}

/// Record one affiliation change of the managed room `room` as an XEP-0045
/// administration request does, with the store's commit ending as `fault`
/// says, and answer with the request's reply: `Ok` when the change is
/// recorded, otherwise the stanza error's defined condition.
///
/// # Panics
/// Panics if no enrolled scope manages `room` on this state.
#[cfg(feature = "test-support")]
pub async fn record_room_affiliation_under_commit_fault(
    state: &WebSocketState,
    room: &jid::BareJid,
    initiator: &jid::BareJid,
    target: &jid::BareJid,
    affiliation: waddle_xmpp::Affiliation,
    fault: crate::permissions::host_grant::HostGrantCommitFault,
) -> Result<(), xmpp_parsers::stanza_error::DefinedCondition> {
    use crate::permissions::host_grant::{with_host_grant_commit_fault, RoomGate};
    let RoomGate::Managed(grants) = state.deps.app_state.host_grants.room(room).await else {
        panic!("the room is not a managed room of this state");
    };
    with_host_grant_commit_fault(
        fault,
        crate::server::routes::websocket::handlers::iq::muc_admin_host_grant::record_host_grant_affiliation(
            state,
            &grants,
            initiator,
            &crate::permissions::host_grant::PrincipalEvidence::NoStream,
            target,
            affiliation,
        ),
    )
    .await
    .map_err(|refusal| refusal.error.defined_condition)
}

/// Record one affiliation change of a managed room as an XEP-0045
/// administration request does, against `grants`, the room's grants as the
/// request read them: a snapshot older than the scope's generation is the
/// request that another change overtook between its read and its commit.
/// Answers with the request's reply: `Ok` when the change is recorded,
/// otherwise the stanza error's defined condition.
#[cfg(feature = "test-support")]
pub async fn record_room_affiliation_with_grants(
    state: &WebSocketState,
    grants: &crate::permissions::host_grant::ManagedRoomGrants,
    initiator: &jid::BareJid,
    target: &jid::BareJid,
    affiliation: waddle_xmpp::Affiliation,
) -> Result<(), xmpp_parsers::stanza_error::DefinedCondition> {
    crate::server::routes::websocket::handlers::iq::muc_admin_host_grant::record_host_grant_affiliation(
        state,
        grants,
        initiator,
        &crate::permissions::host_grant::PrincipalEvidence::NoStream,
        target,
        affiliation,
    )
    .await
    .map_err(|refusal| refusal.error.defined_condition)
}

/// Fan out the publication of `payload` as item `item_id` on the node
/// `node` of `owner`, as a publish request does once the item is stored.
/// `is_pep` is the request's PEP classification, which is `true` for a
/// request addressed to a service as well as for one to an account.
#[cfg(feature = "test-support")]
pub async fn fan_out_published_item(
    state: &WebSocketState,
    owner: &jid::BareJid,
    node: &str,
    item_id: &str,
    payload: xmpp_parsers::minidom::Element,
    is_pep: bool,
) {
    use crate::server::routes::websocket::handlers::pubsub_fanout::{
        fan_out_publish, FanOutRequest,
    };
    let item = waddle_xmpp::pubsub::PubSubItem {
        id: Some(item_id.to_owned()),
        publisher: None,
        payload: Some(payload),
    };
    fan_out_publish(
        state,
        FanOutRequest {
            owner,
            node,
            published_item: &item,
            item_id,
            publisher: None,
            is_pep,
        },
    )
    .await;
}

/// Run the topology bootstrap a WebSocket server runs at startup against
/// this state: its catalog, Spaces and community nodes, room actors and
/// seeds.
#[cfg(feature = "test-support")]
pub async fn bootstrap_fresh_topology(state: &Arc<WebSocketState>) -> Result<(), String> {
    let account_domain =
        waddle_xmpp::identity::CanonicalDomain::parse_exact(&state.deps.auth_state.xmpp_domain)
            .map_err(|error| error.to_string())?;
    crate::server::topology::bootstrap_fresh_xmpp_topology(
        &state.deps.app_state,
        Arc::clone(&state.deps.protocol.pubsub_storage),
        &state.deps.default_services,
        &account_domain,
        &state.deps.protocol.room_registry,
    )
    .await
    .map_err(|error| error.to_string())
}

/// Record `member` as a member of the group DM `group_dm_id` through the
/// group-DM member writers (the permission relation and its mirror).
#[cfg(feature = "test-support")]
pub async fn persist_group_dm_member(
    state: &crate::server::AppState,
    group_dm_id: &str,
    member: &jid::BareJid,
) -> Result<(), waddle_xmpp::XmppError> {
    let room = waddle_xmpp::managed_room_jid(
        group_dm_id,
        state.default_tenant_scope().muc_domain.as_str(),
    )
    .map_err(|error| waddle_xmpp::XmppError::bad_request(Some(error.to_string())))?;
    crate::admin::channels::persist_group_dm_member_tuple(state, &room, member).await
}

/// [`persist_group_dm_member`] for the group DM behind the managed room
/// `room`, at any tenant's MUC service.
#[cfg(feature = "test-support")]
pub async fn persist_group_dm_member_in_room(
    state: &crate::server::AppState,
    room: &jid::BareJid,
    member: &jid::BareJid,
) -> Result<(), waddle_xmpp::XmppError> {
    crate::admin::channels::persist_group_dm_member_tuple(state, room, member).await
}

/// Plan the extension bot of `plugin` posting `body` into `room`, as the
/// extension host does before it submits the message, and return the
/// planner's refusal: `None` when the bot was seated and the post planned.
#[cfg(feature = "test-support")]
pub async fn extension_bot_groupchat_refusal(
    state: &Arc<WebSocketState>,
    plugin: &str,
    room: &jid::BareJid,
    body: &str,
) -> Option<String> {
    use crate::server::routes::interpret::{
        plan_extension_bot_groupchat, BotOccupancy, ExtensionRoomMessage,
    };
    let plugin = waddle_extensions::PluginId::try_new(plugin).expect("plugin id");
    let bot = state
        .deps
        .default_services
        .extension_bot_jid(&plugin)
        .expect("extension bot JID");
    let message = ExtensionRoomMessage {
        plugin,
        body: waddle_extensions::DisplayText::try_new(body).expect("message body"),
        room: waddle_extensions::RoomJid::try_new(room.to_string()).expect("room JID"),
        preferred_nick: None,
        stanza_id: None,
        thread_id: None,
        reply_to: None,
        markup: Vec::new(),
        extensions: None,
    };
    let deps = crate::server::routes::websocket::interpret_loop::build_interpret_deps(state, None);
    let mut occupancy = BotOccupancy::default();
    plan_extension_bot_groupchat(
        &deps,
        room.clone(),
        bot,
        message,
        state,
        None,
        &mut occupancy,
    )
    .await
    .err()
    .map(|refusal| refusal.to_string())
}

/// Build all fixture schemas before creating an authority that starts maintenance.
///
/// `start_ingress` runs only after the WebSocket state's final schema constructor
/// completes. The returned handle is the exact authority installed in the state,
/// so callers can bind recovery and join its real maintenance task.
///
/// # Panics
/// Panics if database schema or WebSocket fixture construction fails.
pub async fn websocket_state_with_ingress_factory<F, Fut>(
    db_pool: Arc<DatabasePool>,
    start_ingress: F,
) -> (Arc<WebSocketState>, Arc<IngressAuthority>)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = IngressAuthority>,
{
    let state = build_websocket_state_with_ingress(db_pool, move || async move {
        Some(Arc::new(start_ingress().await))
    })
    .await;
    let ingress = Arc::clone(&state.deps.protocol.ingress);
    (state, ingress)
}

async fn build_websocket_state_with_ingress<F, Fut>(
    db_pool: Arc<DatabasePool>,
    start_ingress: F,
) -> Arc<WebSocketState>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<Arc<IngressAuthority>>>,
{
    let database = db_pool.global().clone();
    let pending_delivery_storage = Arc::new(
        DatabasePendingDeliveryStorage::from_database(
            database.clone(),
            waddle_xmpp::pending_delivery::QuotaPolicy::Unlimited,
        )
        .await
        .expect("database-backed pending delivery test storage"),
    );
    let notification_settings_projection =
        Arc::new(NotificationSettingsProjectionStore::new(database.clone()));
    NotificationOutboxStore::try_new(database)
        .await
        .expect("notification outbox test schema");
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            db_pool: Some(db_pool),
            pending_delivery_storage: Some(pending_delivery_storage),
            notification_settings_projection: Some(notification_settings_projection),
            ..Default::default()
        },
        start_ingress,
    )
    .await
}

/// Bind `resource` as a live local connection the way a WebSocket bind
/// does, and return the receiver of its outbound channel.
///
/// The account coordinator is the only account authority, and live delivery
/// hands a stanza only to the local registry entry that carries the binding
/// the coordinator names. A suite that drives ingress effects without a
/// socket therefore records the binding at the coordinator (published, then
/// confirmed active), registers the connection entry for that exact binding
/// and mirrors it into the `UserActor`, as registration does.
///
/// # Panics
/// Panics if the state has no selected coordinator or the coordinator does
/// not activate the binding.
pub async fn bind_live_resource(
    state: &WebSocketState,
    resource: &jid::FullJid,
    capacity: usize,
) -> tokio::sync::mpsc::Receiver<waddle_xmpp::registry::OutboundStanza> {
    use crate::account_coordinator::{
        AccountBindingAuthority, ConfirmOutcome, CoordinatorBindingPublisher, PublishOutcome,
    };
    use waddle_xmpp::ownership::joint_identity::ResourceLifetime;
    use waddle_xmpp::ownership::{BindingRef, ConnectionRef, NodeLeaseIdentity};
    let authority = state
        .deps
        .app_state
        .account_authority()
        .authority()
        .cloned()
        .expect("the fixture selects the account coordinator");
    let publisher = CoordinatorBindingPublisher::new(authority as Arc<dyn AccountBindingAuthority>);
    let binding = BindingRef::fresh(ConnectionRef::fresh(NodeLeaseIdentity::local_process()));
    let PublishOutcome::Published(published) = publisher
        .publish(resource, &binding, ResourceLifetime::fresh())
        .await
        .expect("the coordinator answers the bind")
    else {
        panic!("the coordinator did not publish the binding of {resource}");
    };
    let (sender, receiver) = tokio::sync::mpsc::channel(capacity);
    let registry = &state.deps.protocol.connection_registry;
    registry.register_entry(
        resource.clone(),
        waddle_xmpp::registry::ConnectionEntry::new_for_binding(sender, binding),
    );
    assert!(
        matches!(
            publisher
                .confirm(resource, &published)
                .await
                .expect("the coordinator answers the confirmation"),
            ConfirmOutcome::Confirmed(_)
        ),
        "the coordinator did not activate the binding of {resource}"
    );
    state
        .deps
        .protocol
        .user_registry
        .ask(waddle_xmpp::registry::RegisterUserResource {
            jid: resource.clone(),
            entry: registry.entry(resource).expect("registered connection"),
        })
        .await
        .expect("registered user resource");
    receiver
}

/// Exercise the production message-intrinsic classifier without starting a server.
#[cfg(feature = "test-support")]
pub fn direct_notification_candidate_from_envelope_for_test(
    message: &xmpp_parsers::message::Message,
    recipient: &jid::BareJid,
    sender: &jid::Jid,
    archive_stanza_id: &waddle_xmpp_core::xep0359::StanzaId,
) -> Result<
    crate::notification_outbox::NotificationCandidate,
    crate::notification_outbox::NotificationOutboxError,
> {
    crate::notification_outbox::direct_candidate_from_envelope(
        message,
        recipient,
        sender,
        archive_stanza_id,
    )
}

/// Reconcile a single groupchat notification recovery row through the production route.
#[cfg(feature = "test-support")]
pub async fn reconcile_groupchat_notification_recovery_for_test(
    state: &WebSocketState,
    recovery: &waddle_xmpp::inbox::storage::GroupchatNotificationRecovery,
) -> Result<crate::ingress::RecoverySweepOutcome, crate::ingress_uow::IngressUowError> {
    crate::server::routes::interpret::reconcile_groupchat_notification_recovery(state, recovery)
        .await
}

/// Run one pending-delivery notification recovery pass and return its outcome.
#[cfg(feature = "test-support")]
pub async fn recover_pending_notifications_for_test(state: &WebSocketState) -> (usize, bool) {
    let result =
        crate::server::routes::interpret::reconcile_xep0357_notification_candidates_for_sweep(
            state,
            16,
            &mut crate::server::routes::interpret::PendingNotificationRecoveryCursor::default(),
        )
        .await;
    (result.completed, result.had_failure)
}

/// Run the production notification loops with an explicit timer for wake tests.
/// The returned tasks can be aborted by the fixture when its assertions finish.
#[cfg(feature = "test-support")]
pub fn spawn_notification_loops(
    state: &Arc<WebSocketState>,
    interval: std::time::Duration,
) -> [tokio::task::JoinHandle<()>; 2] {
    [
        tokio::spawn(
            crate::server::session_janitors::run_notification_outbox_loop(
                Arc::downgrade(state),
                interval,
                state.deps.protocol.ingress.notification_outbox_wake(),
                128,
                7,
                128,
            ),
        ),
        tokio::spawn(
            crate::server::session_janitors::run_push_service_publish_job_loop(
                Arc::downgrade(state),
                interval,
                state.deps.protocol.push_service.publish_job_wake(),
                128,
            ),
        ),
    ]
}

/// Drive the production unanswered-call scan without waiting for the ring deadline.
#[cfg(feature = "test-support")]
pub async fn sweep_unanswered_calls_for_test(
    outbox: &crate::notification_outbox::NotificationOutboxStore,
    mam: &dyn waddle_xmpp::mam::MamStorage,
    settings: &crate::notification_settings_projection::NotificationSettingsProjectionStore,
    scan: &mut crate::notification_outbox::UnansweredCallScan,
    now: chrono::DateTime<chrono::Utc>,
    batch_size: usize,
) -> bool {
    crate::notification_outbox::sweep_unanswered_calls(outbox, mam, settings, scan, now, batch_size)
        .await
}

/// Start the room observer actors of `state` as startup does: one per
/// observer of every tenant that runs one, followed from then on as the
/// tenants' extension runtimes change.
///
/// # Panics
/// Panics if the observers cannot be started.
pub async fn start_room_observers(state: &Arc<WebSocketState>) {
    crate::room_observation::RoomObservationActors::start(state)
        .await
        .expect("room observers start");
}

/// The generations of the observer actors that run for each tenant that runs
/// any.
#[must_use]
pub fn running_room_observers(
    state: &WebSocketState,
) -> std::collections::BTreeMap<waddle_broker_core::identity::TenantId, Vec<u64>> {
    state
        .deps
        .protocol
        .ingress
        .room_observers()
        .map(|actors| actors.running_observers())
        .unwrap_or_default()
}

/// Make `manager` the extension runtime of `tenant_id`, or remove the
/// tenant's runtime when it is `None`, as a reconcile of the tenant runtimes
/// that rebuilt or dropped it does. The tenant must be one `state` serves
/// and the state's runtimes must come from fixed managers.
///
/// # Panics
/// Panics if the tenant is not served.
pub async fn replace_tenant_extension_manager(
    state: &Arc<WebSocketState>,
    tenant_id: &waddle_broker_core::identity::TenantId,
    manager: Option<Arc<waddle_extensions::ExtensionManager>>,
) {
    crate::server::routes::websocket::test_state::replace_extension_manager(
        state, tenant_id, manager,
    )
    .await;
}

/// The resources that completed beneath a remote carbon obligation, read as
/// the effect executor reads them before a fanout.
#[cfg(feature = "test-support")]
pub async fn carbon_completed_resources_for_test(
    uow: &IngressUnitOfWork,
    message: waddle_xmpp::ingress::MessageKey,
    receipt: &crate::ingress::EffectReceiptKey,
) -> Result<Vec<jid::FullJid>, IngressUowError> {
    crate::ingress_uow::CarbonReceiptRepository::load(uow, message, receipt).await
}

/// Record the resources a remote carbon fanout reached, and settle its
/// obligation when `complete`; the answer is whether it settled.
#[cfg(feature = "test-support")]
pub async fn carbon_progress_for_test(
    uow: &IngressUnitOfWork,
    message: waddle_xmpp::ingress::MessageKey,
    receipt: &crate::ingress::EffectReceiptKey,
    recipients: &[jid::FullJid],
    complete: bool,
) -> Result<bool, IngressUowError> {
    crate::ingress_uow::CarbonReceiptRepository::record_progress(
        uow, message, receipt, recipients, complete,
    )
    .await
}

/// The resources a lost carbon fanout may already have reached.
#[cfg(feature = "test-support")]
pub async fn carbon_attempted_resources_for_test(
    db: &Database,
    message: waddle_xmpp::ingress::MessageKey,
    receipt: &crate::ingress::EffectReceiptKey,
) -> Result<Vec<jid::FullJid>, IngressUowError> {
    crate::ingress_uow::CarbonReceiptRepository::attempted_resources(db, message, receipt).await
}

/// The intents a message's recorded carbon authority carries.
#[cfg(feature = "test-support")]
pub async fn carbon_authority_intents_for_test(
    db: &Database,
    message: waddle_xmpp::ingress::MessageKey,
) -> Result<Vec<waddle_xmpp::ingress::IngressEffectIntent>, IngressUowError> {
    crate::ingress_uow::CarbonReceiptRepository::load_authority(db, message)
        .await
        .map(|(_, intents)| intents)
}
