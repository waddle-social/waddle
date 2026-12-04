//! Each tenant a server hosts runs its own extension runtime: the plugins
//! its manifest enables out of the deployment's catalog, bound to the
//! tenant, signing with a key of its own and holding its own XEP-0050
//! commands. Compiled components are shared; nothing else is.
//!
//! The cases check that one tenant's runtime never serves another: its
//! commands, its host tools, its route nodes and its launch tokens.
#![cfg(feature = "test-support")]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jid::{BareJid, DomainPart, FullJid};
use waddle_broker_core::identity::TenantId;
use waddle_extensions::host_tools::{
    DenyingExtensionHostTools, ExtensionHostTools, InvocationContext, InvocationKind,
    ListChannelsRequest,
};
use waddle_extensions::runtime::DenyingExtensionInferenceHost;
use waddle_extensions::{
    DisplayText, ExtensionCapability, ExtensionConfig, ExtensionLoader, ExtensionManager,
    ExtensionModuleConfig, ExtensionRouteDescriptor, ExtensionRouteScope, ExtensionRouteSurface,
    PayloadNamespace, PluginId, PubSubNode, RouteId, WaddleId,
};
use waddle_server::auth::session::Session;
use waddle_server::server::extension_host_adapter::{
    ExtensionHostAdapter, ExtensionHostAdapterError, ExtensionInvocation, HostMessageTarget,
    HostSendMessage,
};
use waddle_server::server::tenancy_bootstrap::{
    TenantExtensionModuleSpec, TenantExtensionsPolicySpec, TenantFederationSpec, TenantManifestSpec,
};
use waddle_server::server::tenant_extensions::{
    effective_plugins, tenant_launch_signing_key, ExtensionCommandInstaller,
    TenantExtensionRuntime, TenantExtensions, TenantExtensionsInput,
};
use waddle_server::test_support::{
    dispatch_bound_iq, early_message_replies, extension_route_room_verdict, make_deployment_owner,
    seed_local_account, websocket_state_with_tenant_extension_managers,
    websocket_state_with_tenants, websocket_state_with_tenants_and_extensions,
    ExtensionRouteRoomVerdict,
};
use waddle_xmpp::commands::{CommandContext, CommandResult};
use waddle_xmpp::telemetry::attributes::TenantExtensionsFault;

/// The default tenant of the multi-tenant fixture.
const DEFAULT: &str = "example.com";
/// The second tenant.
const OTHER: &str = "other.test";
/// The catalog's fixture plugin, a real component.
const FIXTURE: &str = "message-hook-fixture";
/// An extension command node (`urn:waddle:extension:1:*`).
const PROBE_NODE: &str = "urn:waddle:extension:1:probe";

fn tenant_id(id: &str) -> TenantId {
    TenantId::parse(id).expect("tenant id")
}

fn plugin(id: &str) -> PluginId {
    PluginId::try_new(id).expect("plugin id")
}

fn manifest(id: &str, extensions: Option<Vec<&str>>) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: id.to_owned(),
        hostnames: vec![id.to_owned()],
        federation: TenantFederationSpec::default(),
        extensions: extensions.map(|plugins| TenantExtensionsPolicySpec {
            // The fixture component reads its configuration as a number.
            modules: plugins
                .iter()
                .map(|plugin| {
                    (
                        (*plugin).to_owned(),
                        TenantExtensionModuleSpec {
                            config: serde_json::json!(0),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            enabled_plugins: plugins.into_iter().map(str::to_owned).collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn input(id: &str, manifest: Option<TenantManifestSpec>, default: bool) -> TenantExtensionsInput {
    TenantExtensionsInput {
        tenant_id: tenant_id(id),
        account_domain: id.parse::<DomainPart>().expect("account domain"),
        muc_domain: format!("muc.{id}").parse().expect("MUC domain"),
        extensions_service: format!("extensions.{id}")
            .parse()
            .expect("extensions service"),
        manifest,
        deployment_default: default,
    }
}

fn catalog(names: &[&str]) -> BTreeSet<PluginId> {
    names.iter().map(|name| plugin(name)).collect()
}

// --- Effective plugins: catalog ∩ the tenant's enabledPlugins -------------

#[test]
fn the_default_tenant_without_a_manifest_runs_the_whole_catalog() {
    let catalog = catalog(&["alpha", "beta"]);
    assert_eq!(
        effective_plugins(&catalog, &input(DEFAULT, None, true)),
        Ok(catalog.clone())
    );
}

#[test]
fn another_tenant_without_a_manifest_or_an_extensions_section_runs_nothing() {
    let catalog = catalog(&["alpha", "beta"]);
    assert_eq!(
        effective_plugins(&catalog, &input(OTHER, None, false)),
        Ok(BTreeSet::new())
    );
    assert_eq!(
        effective_plugins(&catalog, &input(OTHER, Some(manifest(OTHER, None)), false)),
        Ok(BTreeSet::new())
    );
}

#[test]
fn a_tenant_runs_the_catalog_plugins_its_manifest_enables() {
    let catalog = catalog(&["alpha", "beta"]);
    let enabled = manifest(OTHER, Some(vec!["beta", "not-in-catalog"]));
    assert_eq!(
        effective_plugins(&catalog, &input(OTHER, Some(enabled), false)),
        Ok(self::catalog(&["beta"]))
    );
}

#[test]
fn an_invalid_plugin_entry_disables_that_tenants_extensions_only() {
    let catalog = catalog(&["alpha", "beta"]);
    let invalid = manifest(OTHER, Some(vec!["beta", "Not A Plugin!"]));
    assert_eq!(
        effective_plugins(&catalog, &input(OTHER, Some(invalid), false)),
        Err(TenantExtensionsFault::InvalidPluginEntry)
    );
    let valid = manifest(DEFAULT, Some(vec!["alpha"]));
    assert_eq!(
        effective_plugins(&catalog, &input(DEFAULT, Some(valid), true)),
        Ok(self::catalog(&["alpha"]))
    );
}

// --- Launch signing keys ---------------------------------------------------

#[test]
fn each_tenant_signs_launches_with_a_key_of_its_own() {
    let root = b"server-session-key-of-thirty-two!";
    let default = tenant_launch_signing_key(root, &tenant_id(DEFAULT)).expect("default key");
    let other = tenant_launch_signing_key(root, &tenant_id(OTHER)).expect("other key");
    assert_ne!(
        default, other,
        "a launch token signed by one tenant never verifies in another"
    );
    assert_eq!(
        default,
        tenant_launch_signing_key(root, &tenant_id(DEFAULT)).expect("default key again"),
        "a tenant's key is stable across rebuilds and replicas"
    );
}

// --- The registry ----------------------------------------------------------

/// Registers nothing.
struct NoCommands;

#[async_trait::async_trait]
impl ExtensionCommandInstaller for NoCommands {
    async fn install(&self, _runtime: &TenantExtensionRuntime) {}
}

fn fixture_catalog(cache: &tempfile::TempDir) -> ExtensionConfig {
    ExtensionConfig {
        enabled: true,
        cache_dir: cache.path().display().to_string(),
        modules: vec![ExtensionModuleConfig {
            room_observation: None,
            runtime_limits: Default::default(),
            name: FIXTURE.into(),
            namespace: "urn:test:message-hook".into(),
            registry: Default::default(),
            digest: None,
            tag: None,
            config: serde_json::json!(0),
            capability_grants: vec![ExtensionCapability::MessageEnrich],
            allowed_http_origins: vec![],
            provider_room_grants: vec![],
            config_secret_files: Default::default(),
            local_path: Some(
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../waddle-extensions/tests/it/fixtures/message_hook.wat")
                    .to_string_lossy()
                    .into_owned(),
            ),
        }],
    }
}

fn registry(loader: &Arc<ExtensionLoader>, cache: &tempfile::TempDir) -> TenantExtensions {
    TenantExtensions::new(
        Arc::clone(loader),
        fixture_catalog(cache),
        b"server-session-key-of-thirty-two!",
        Arc::new(DenyingExtensionHostTools),
        Arc::new(DenyingExtensionInferenceHost),
        Arc::new(NoCommands),
    )
}

#[tokio::test]
async fn tenants_share_compiled_components_but_never_a_runtime() {
    let cache = tempfile::tempdir().expect("cache");
    let loader = Arc::new(ExtensionLoader::try_new().expect("loader"));
    let extensions = registry(&loader, &cache);
    let (changed, errors) = extensions
        .reconcile(&[
            input(DEFAULT, None, true),
            input(OTHER, Some(manifest(OTHER, Some(vec![FIXTURE]))), false),
        ])
        .await;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(changed.len(), 2);

    let default = extensions
        .runtime(&tenant_id(DEFAULT))
        .expect("default runtime");
    let other = extensions
        .runtime(&tenant_id(OTHER))
        .expect("other runtime");
    assert_eq!(loader.cached_components(), 1, "one artifact compiles once");
    assert!(!Arc::ptr_eq(default.manager(), other.manager()));
    assert_eq!(default.manager().tenant_id(), Some(&tenant_id(DEFAULT)));
    assert_eq!(other.manager().tenant_id(), Some(&tenant_id(OTHER)));
    assert!(!Arc::ptr_eq(default.commands(), other.commands()));
    assert_ne!(default.generation(), other.generation());
}

#[tokio::test]
async fn a_tenant_without_extensions_has_no_runtime() {
    let cache = tempfile::tempdir().expect("cache");
    let loader = Arc::new(ExtensionLoader::try_new().expect("loader"));
    let extensions = registry(&loader, &cache);
    let (_, errors) = extensions
        .reconcile(&[
            input(DEFAULT, None, true),
            input(OTHER, Some(manifest(OTHER, None)), false),
        ])
        .await;
    assert!(errors.is_empty(), "{errors:?}");
    assert!(extensions.runtime(&tenant_id(DEFAULT)).is_some());
    assert!(extensions.runtime(&tenant_id(OTHER)).is_none());
    assert!(extensions.manager(&tenant_id(OTHER)).is_none());
}

#[tokio::test]
async fn a_policy_change_or_removal_retires_only_that_tenants_runtime() {
    let cache = tempfile::tempdir().expect("cache");
    let loader = Arc::new(ExtensionLoader::try_new().expect("loader"));
    let extensions = registry(&loader, &cache);
    let enabled = input(OTHER, Some(manifest(OTHER, Some(vec![FIXTURE]))), false);
    extensions
        .reconcile(&[input(DEFAULT, None, true), enabled.clone()])
        .await;
    let default = extensions
        .runtime(&tenant_id(DEFAULT))
        .expect("default runtime");
    let other = extensions
        .runtime(&tenant_id(OTHER))
        .expect("other runtime");

    // An invalid entry disables the tenant's extensions and nothing else.
    let invalid = input(
        OTHER,
        Some(manifest(OTHER, Some(vec![FIXTURE, "Not A Plugin!"]))),
        false,
    );
    let (changed, _) = extensions
        .reconcile(&[input(DEFAULT, None, true), invalid])
        .await;
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].tenant_id, tenant_id(OTHER));
    assert!(changed[0].runtime.is_none());
    assert!(other.live().is_cancelled(), "the retired runtime stops");
    assert!(extensions.runtime(&tenant_id(OTHER)).is_none());
    let unchanged = extensions
        .runtime(&tenant_id(DEFAULT))
        .expect("default runtime");
    assert!(
        Arc::ptr_eq(&default, &unchanged),
        "the default runtime is kept"
    );
    assert!(!default.live().is_cancelled());

    // Re-enabled, it gets a new runtime of a later generation.
    extensions
        .reconcile(&[input(DEFAULT, None, true), enabled])
        .await;
    let rebuilt = extensions
        .runtime(&tenant_id(OTHER))
        .expect("rebuilt runtime");
    assert!(rebuilt.generation() > other.generation());

    // Removed from the routing table, its runtime stops.
    let (changed, _) = extensions.reconcile(&[input(DEFAULT, None, true)]).await;
    assert!(changed
        .iter()
        .any(|change| change.tenant_id == tenant_id(OTHER) && change.runtime.is_none()));
    assert!(rebuilt.live().is_cancelled());
    assert!(extensions.runtime(&tenant_id(OTHER)).is_none());
}

// --- Commands --------------------------------------------------------------

/// Registers [`PROBE_NODE`] in each runtime; a run records the tenant of
/// the runtime it ran in.
struct ProbeCommands {
    runs: Arc<Mutex<Vec<TenantId>>>,
}

#[async_trait::async_trait]
impl ExtensionCommandInstaller for ProbeCommands {
    async fn install(&self, runtime: &TenantExtensionRuntime) {
        let runs = Arc::clone(&self.runs);
        let tenant = runtime.tenant_id().clone();
        runtime
            .commands()
            .register(PROBE_NODE, "Probe", move |ctx: CommandContext| {
                let runs = Arc::clone(&runs);
                let tenant = tenant.clone();
                async move {
                    runs.lock().expect("runs").push(tenant);
                    CommandResult::Completed {
                        session_id: ctx.command.session_id,
                        form: None,
                        notes: vec![],
                    }
                }
            })
            .await;
    }
}

async fn empty_manager() -> Arc<ExtensionManager> {
    Arc::new(
        ExtensionManager::from_config(ExtensionConfig {
            enabled: false,
            ..Default::default()
        })
        .await
        .expect("empty manager"),
    )
}

fn execute(to: &str, id: &str) -> xmpp_parsers::iq::Iq {
    let command = minidom::Element::builder("command", "http://jabber.org/protocol/commands")
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), PROBE_NODE)
        .attr(minidom::rxml::xml_ncname!("action").to_owned(), "execute")
        .build();
    xmpp_parsers::iq::Iq::Set {
        from: None,
        to: Some(to.parse().expect("command target")),
        id: id.to_owned(),
        payload: command,
    }
}

async fn runs_after(runs: &Arc<Mutex<Vec<TenantId>>>, count: usize) -> Vec<TenantId> {
    for _ in 0..100 {
        if runs.lock().expect("runs").len() >= count {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    runs.lock().expect("runs").clone()
}

async fn command_state(
    with_other_runtime: bool,
) -> (
    Arc<waddle_server::test_support::WebSocketState>,
    Arc<Mutex<Vec<TenantId>>>,
) {
    let runs = Arc::new(Mutex::new(Vec::new()));
    let mut tenants = vec![(input(DEFAULT, None, true), empty_manager().await)];
    if with_other_runtime {
        tenants.push((input(OTHER, None, false), empty_manager().await));
    }
    let extensions = Arc::new(
        TenantExtensions::fixed(
            tenants,
            &ProbeCommands {
                runs: Arc::clone(&runs),
            },
        )
        .await,
    );
    let state =
        websocket_state_with_tenants_and_extensions(&[manifest(OTHER, None)], extensions).await;
    (state, runs)
}

#[tokio::test]
async fn an_account_of_a_tenant_without_extensions_runs_no_extension_command() {
    let (state, runs) = command_state(false).await;
    let bob: FullJid = format!("bob@{OTHER}/web").parse().expect("bob");
    let replies =
        dispatch_bound_iq(&state, &bob, execute(&format!("extensions.{OTHER}"), "b-1")).await;
    assert!(
        replies.iter().any(|reply| reply.contains("item-not-found")),
        "{replies:?}"
    );
    assert!(
        runs_after(&runs, 1).await.is_empty(),
        "the default tenant's command never runs for another tenant's account"
    );

    let alice: FullJid = format!("alice@{DEFAULT}/web").parse().expect("alice");
    dispatch_bound_iq(&state, &alice, execute("extensions.example.com", "a-1")).await;
    assert_eq!(runs_after(&runs, 1).await, vec![tenant_id(DEFAULT)]);
}

#[tokio::test]
async fn an_extension_command_runs_in_the_runtime_of_the_senders_tenant() {
    let (state, runs) = command_state(true).await;
    let bob: FullJid = format!("bob@{OTHER}/web").parse().expect("bob");
    dispatch_bound_iq(&state, &bob, execute(&format!("extensions.{OTHER}"), "b-1")).await;
    assert_eq!(runs_after(&runs, 1).await, vec![tenant_id(OTHER)]);
}

#[tokio::test]
async fn an_account_of_no_served_tenant_runs_no_extension_command() {
    let (state, runs) = command_state(false).await;
    let carol: FullJid = "carol@gone.test/web".parse().expect("carol");
    let replies = dispatch_bound_iq(&state, &carol, execute("extensions.example.com", "c-1")).await;
    assert!(
        replies.iter().any(|reply| reply.contains("item-not-found")),
        "{replies:?}"
    );
    assert!(
        runs_after(&runs, 1).await.is_empty(),
        "a session no tenant serves never runs in the default tenant's runtime"
    );
}

// --- Host tools ------------------------------------------------------------

fn context(tenant: Option<&str>, requester: &str) -> InvocationContext {
    InvocationContext {
        tenant_id: tenant.map(tenant_id),
        waddle_id: WaddleId::try_new("host-tools").expect("waddle id"),
        plugin_id: plugin(FIXTURE),
        requester: Some(requester.parse().expect("requester")),
        source_room: None,
        kind: InvocationKind::Command,
        provider_room_grants: Vec::new(),
    }
}

#[tokio::test]
async fn host_tools_act_only_for_the_invoking_runtimes_tenant() {
    let state = websocket_state_with_tenants(&[manifest(OTHER, None)]).await;
    seed_local_account(&state, "alice").await;
    let host = ExtensionHostAdapter::new(Arc::clone(&state));
    let alice = format!("alice@{DEFAULT}");

    ExtensionHostTools::list_channels(&host, &context(Some(DEFAULT), &alice), ListChannelsRequest)
        .await
        .expect("the default tenant's runtime acts for its own account");

    assert!(
        ExtensionHostTools::list_channels(&host, &context(None, &alice), ListChannelsRequest)
            .await
            .is_err(),
        "an invocation bound to no tenant is denied"
    );
    assert!(
        ExtensionHostTools::list_channels(
            &host,
            &context(Some(OTHER), &alice),
            ListChannelsRequest
        )
        .await
        .is_err(),
        "another tenant's runtime never acts for this tenant's account"
    );
}

// --- Route rooms -----------------------------------------------------------

fn board_route() -> ExtensionRouteDescriptor {
    ExtensionRouteDescriptor {
        plugin: plugin("board"),
        id: RouteId::try_new("board").expect("route id"),
        label: DisplayText::try_new("Board").expect("label"),
        scope: ExtensionRouteScope::Channel,
        surface: ExtensionRouteSurface::List,
        state_node: PubSubNode::try_new("urn:example:board:{room}").expect("state node"),
        payload_namespace: PayloadNamespace::try_new("urn:example:board").expect("namespace"),
    }
}

fn board_manager() -> Arc<ExtensionManager> {
    Arc::new(ExtensionManager::with_route_descriptors_for_test(vec![
        board_route(),
    ]))
}

fn service(id: &str) -> BareJid {
    format!("extensions.{id}")
        .parse()
        .expect("extensions service")
}

fn board_node(room: &str) -> String {
    format!("urn:example:board:{room}")
}

#[tokio::test]
async fn a_route_node_of_a_tenant_without_extensions_serves_no_room() {
    let state = websocket_state_with_tenant_extension_managers(
        &[manifest(OTHER, None)],
        board_manager(),
        Vec::new(),
    )
    .await;
    assert_eq!(
        extension_route_room_verdict(
            &state,
            &service(OTHER),
            &board_node("board-room@muc.other.test")
        )
        .await,
        ExtensionRouteRoomVerdict::Denied,
        "never PubSub's affiliation rules: the tenant runs no route"
    );
    assert_eq!(
        extension_route_room_verdict(
            &state,
            &service(DEFAULT),
            &board_node("board-room@muc.other.test")
        )
        .await,
        ExtensionRouteRoomVerdict::Denied,
        "the default tenant's route never names another tenant's room"
    );
    assert_eq!(
        extension_route_room_verdict(
            &state,
            &service(DEFAULT),
            &board_node("board-room@muc.example.com")
        )
        .await,
        ExtensionRouteRoomVerdict::Room("board-room@muc.example.com".parse().expect("room")),
    );
}

#[tokio::test]
async fn a_tenants_route_node_serves_only_that_tenants_rooms() {
    let state = websocket_state_with_tenant_extension_managers(
        &[manifest(OTHER, None)],
        board_manager(),
        vec![(tenant_id(OTHER), board_manager())],
    )
    .await;
    assert_eq!(
        extension_route_room_verdict(
            &state,
            &service(OTHER),
            &board_node("board-room@muc.example.com")
        )
        .await,
        ExtensionRouteRoomVerdict::Denied,
    );
    assert_eq!(
        extension_route_room_verdict(
            &state,
            &service(OTHER),
            &board_node("board-room@muc.other.test")
        )
        .await,
        ExtensionRouteRoomVerdict::Room("board-room@muc.other.test".parse().expect("room")),
    );
}

// --- Rooms of another tenant -----------------------------------------------

/// A command invocation of the default tenant's runtime by `alice`, an
/// owner of the deployment.
fn default_invocation() -> ExtensionInvocation {
    ExtensionInvocation {
        tenant_id: tenant_id(DEFAULT),
        session: Some(Session::new(&format!("alice@{DEFAULT}"), "alice", "alice")),
        actor_jid: format!("alice@{DEFAULT}/extension")
            .parse()
            .expect("invoking resource"),
        plugin_id: plugin(FIXTURE),
        source_room: None,
        kind: InvocationKind::Command,
        provider_room_grants: Vec::new(),
    }
}

async fn deployment_owner_state() -> Arc<waddle_server::test_support::WebSocketState> {
    let state = websocket_state_with_tenants(&[manifest(OTHER, None)]).await;
    seed_local_account(&state, "alice").await;
    make_deployment_owner(&state, "alice").await;
    state
}

fn other_tenants_room() -> BareJid {
    waddle_xmpp::managed_room_jid("chan-b", &format!("muc.{OTHER}")).expect("room of B")
}

#[tokio::test]
async fn host_tools_never_read_the_occupants_of_another_tenants_room() {
    let state = deployment_owner_state().await;
    let host = ExtensionHostAdapter::new(Arc::clone(&state));
    let listed = host
        .list_muc_members(&default_invocation(), &other_tenants_room())
        .await;
    assert!(
        matches!(listed, Err(ExtensionHostAdapterError::NotAuthorized)),
        "deployment ownership is no standing in another tenant's room: {listed:?}"
    );
}

#[tokio::test]
async fn host_tools_never_send_to_another_tenants_room() {
    let state = deployment_owner_state().await;
    state
        .deps
        .app_state
        .db_pool
        .global()
        .guard()
        .await
        .expect("guard")
        .execute(
            &format!(
                "INSERT INTO extension_grants (grant_id, tenant_id, plugin_id, scope, room_jid, granted_at) \
                 VALUES ('6f1c1f0e-8a52-4c1e-9d55-0d7b8f3c2a10', '{DEFAULT}', '{FIXTURE}', 0, NULL, '2026-01-01T00:00:00Z')"
            ),
            (),
        )
        .await
        .expect("the default tenant's send grant");
    let host = ExtensionHostAdapter::new(Arc::clone(&state));
    let sent = host
        .send_message(
            &default_invocation(),
            HostSendMessage {
                target: HostMessageTarget::Room(other_tenants_room()),
                stanza_id: waddle_extensions::StanzaId::try_new("s-1").expect("stanza id"),
                body: "hello".to_owned(),
                thread_id: None,
                reply_to: None,
                markup: Vec::new(),
                extensions: None,
                commit_deadline: None,
            },
        )
        .await;
    assert!(
        matches!(sent, Err(ExtensionHostAdapterError::NotAuthorized)),
        "a runtime's bot never posts in another tenant's room: {sent:?}"
    );
}

// --- Bots of another tenant -----------------------------------------------

#[tokio::test]
async fn a_bot_of_another_tenant_accepts_no_direct_message() {
    let state = websocket_state_with_tenants(&[manifest(OTHER, Some(vec![FIXTURE]))]).await;
    let bob: FullJid = format!("bob@{OTHER}/web").parse().expect("bob");
    let mut message = xmpp_parsers::message::Message::new(Some(
        format!("{FIXTURE}@extensions.{OTHER}")
            .parse()
            .expect("bot of B"),
    ));
    message.type_ = xmpp_parsers::message::MessageType::Chat;
    message.id = Some(xmpp_parsers::message::Id("dm-1".to_owned()));
    message
        .bodies
        .insert(xmpp_parsers::message::Lang::new(), "hello".to_owned());
    let replies = early_message_replies(&state, &bob, message)
        .await
        .unwrap_or_default();
    assert!(
        replies
            .iter()
            .any(|reply| reply.contains("service-unavailable")),
        "{replies:?}"
    );
}
