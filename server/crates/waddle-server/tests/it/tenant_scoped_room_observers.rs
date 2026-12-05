//! Room observers of a server that hosts several tenants: an observer sees
//! the rooms of the tenant that owns it, and never those of another
//! (umbrella #2927).
//!
//! `example.com` (the default tenant, MUC service `muc.example.com`) and
//! `tenantb.test` (`muc.tenantb.test`) share one process. Each tenant's
//! extension runtime has a manager of its own, bound to the tenant, so
//! `AllHostedRooms` means every room that tenant hosts, an explicit room of
//! another tenant selects nothing, and a room no active tenant hosts, or
//! whose tenant runs no extensions, reaches no observer at all. Two tenants
//! that run the same observer plugin each have their own observer, with its
//! own generation, and never see each other's rooms.
#![cfg(feature = "test-support")]

use std::sync::Arc;

use jid::BareJid;
use waddle_broker_core::identity::TenantId;
use waddle_extensions::types::ExtensionCapability;
use waddle_extensions::{
    ExtensionConfig, ExtensionManager, ExtensionModuleConfig, ObservationGeneration, PluginId,
    RoomObservationConfig, RoomObservationScope,
};
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::test_support::{
    room_observation_subscriptions, websocket_state_with_tenant_extension_managers,
    websocket_state_with_tenants_and_extension_manager, WebSocketState,
};

const TENANT_A: &str = "example.com";
const TENANT_B: &str = "tenantb.test";
const ROOM_A: &str = "general@muc.example.com";
const ROOM_B: &str = "general@muc.tenantb.test";
/// A room at a MUC service that no tenant runs.
const ROOM_ORPHAN: &str = "general@muc.orphan.test";

pub(crate) fn manifests() -> Vec<TenantManifestSpec> {
    [TENANT_A, TENANT_B]
        .into_iter()
        .map(|tenant_id| TenantManifestSpec {
            tenant_id: tenant_id.to_owned(),
            openfga_store_id: None,
            openfga_model_id: None,
            admins: vec![format!("admin@{tenant_id}")],
            placement_mode: None,
            hostnames: vec![tenant_id.to_owned()],
            auth_providers: Vec::new(),
            cors_origins: Vec::new(),
            gif_proxy_origin: None,
            federation: TenantFederationSpec {
                peers: Vec::new(),
                ..Default::default()
            },
            rooms: None,
            ..Default::default()
        })
        .collect()
}

fn room(jid: &str) -> BareJid {
    jid.parse().expect("room jid")
}

/// The fixture component declares the manifest id `message-hook-fixture`,
/// which a module's configured name must match, so a manager loads one
/// observer.
pub(crate) fn observer_module(
    scope: RoomObservationScope,
    generation: u64,
) -> ExtensionModuleConfig {
    let name = "message-hook-fixture";
    ExtensionModuleConfig {
        room_observation: Some(RoomObservationConfig {
            generation: ObservationGeneration::try_new(generation).expect("generation"),
            scope,
            max_concurrent: 1,
        }),
        runtime_limits: Default::default(),
        name: name.to_owned(),
        namespace: "urn:test:message-hook".to_owned(),
        registry: Default::default(),
        digest: None,
        tag: None,
        config: serde_json::json!(1),
        capability_grants: vec![ExtensionCapability::MessageObserve],
        allowed_http_origins: Vec::new(),
        provider_room_grants: Vec::new(),
        config_secret_files: Default::default(),
        local_path: Some(
            std::path::Path::new(
                &std::env::var_os("CARGO_MANIFEST_DIR")
                    .expect("test runner sets CARGO_MANIFEST_DIR"),
            )
            .join("../waddle-extensions/tests/it/fixtures/message_hook.wat")
            .display()
            .to_string(),
        ),
    }
}

/// One observer of `generation` with `scope`, owned by `owner` (or by no
/// tenant).
pub(crate) async fn manager(
    owner: Option<&str>,
    scope: RoomObservationScope,
    generation: u64,
) -> Arc<ExtensionManager> {
    let manager = ExtensionManager::from_config(ExtensionConfig {
        enabled: true,
        modules: vec![observer_module(scope, generation)],
        ..Default::default()
    })
    .await
    .expect("observer manager");
    Arc::new(match owner {
        Some(tenant) => manager.with_tenant_id(TenantId::parse(tenant).expect("tenant id")),
        None => manager,
    })
}

/// The scopes an observer can have: every hosted room, and an explicit list
/// naming a room of each tenant and the orphan room.
fn scopes() -> [RoomObservationScope; 2] {
    [
        RoomObservationScope::AllHostedRooms,
        RoomObservationScope::Rooms(vec![room(ROOM_A), room(ROOM_B), room(ROOM_ORPHAN)]),
    ]
}

/// A manager of `owner` that runs no observer.
pub(crate) async fn idle_manager(owner: &str) -> Arc<ExtensionManager> {
    Arc::new(
        ExtensionManager::from_config(ExtensionConfig {
            enabled: true,
            modules: Vec::new(),
            ..Default::default()
        })
        .await
        .expect("idle manager")
        .with_tenant_id(TenantId::parse(owner).expect("tenant id")),
    )
}

/// A server on which `owner` alone runs an observer with `scope`: the
/// default tenant's runtime when it is the owner, else the owner's own
/// runtime beside an idle default runtime. A manager bound to no tenant is
/// the default tenant's runtime.
async fn state(owner: Option<&str>, scope: RoomObservationScope) -> Arc<WebSocketState> {
    let manager = manager(owner, scope, 1).await;
    match owner {
        Some(TENANT_B) => {
            websocket_state_with_tenant_extension_managers(
                &manifests(),
                idle_manager(TENANT_A).await,
                vec![(TenantId::parse(TENANT_B).expect("tenant id"), manager)],
            )
            .await
        }
        _ => websocket_state_with_tenants_and_extension_manager(&manifests(), manager).await,
    }
}

/// A server on which both tenants run the observer plugin, each with its own
/// observer: tenant A's at generation 1 and tenant B's at generation 2.
async fn state_with_observer_per_tenant(scope: RoomObservationScope) -> Arc<WebSocketState> {
    websocket_state_with_tenant_extension_managers(
        &manifests(),
        manager(Some(TENANT_A), scope.clone(), 1).await,
        vec![(
            TenantId::parse(TENANT_B).expect("tenant id"),
            manager(Some(TENANT_B), scope, 2).await,
        )],
    )
    .await
}

fn observers_of(state: &WebSocketState, jid: &str) -> Vec<PluginId> {
    let mut plugins: Vec<PluginId> = room_observation_subscriptions(state, &room(jid))
        .into_iter()
        .map(|subscription| {
            assert_eq!(subscription.room, room(jid));
            subscription.plugin
        })
        .collect();
    plugins.sort_by_key(|plugin| plugin.as_str().to_owned());
    plugins
}

fn configured(state: &WebSocketState) -> Vec<PluginId> {
    let mut plugins: Vec<PluginId> = state
        .deps
        .protocol
        .extensions
        .runtimes()
        .into_iter()
        .flat_map(|runtime| runtime.manager().configured_room_observers())
        .map(|observer| observer.plugin)
        .collect();
    plugins.sort_by_key(|plugin| plugin.as_str().to_owned());
    plugins
}

#[tokio::test]
async fn observers_of_the_default_tenant_see_its_rooms_and_never_another_tenants() {
    for scope in scopes() {
        let state = state(Some(TENANT_A), scope.clone()).await;
        let all = configured(&state);
        assert_eq!(all.len(), 1, "{scope:?}");
        // Tenant A's own room still reaches the observer.
        assert_eq!(observers_of(&state, ROOM_A), all, "{scope:?}");
        // Tenant B's traffic does not, however the scope selects it.
        assert!(observers_of(&state, ROOM_B).is_empty(), "{scope:?}");
    }
}

#[tokio::test]
async fn observers_of_another_tenant_see_only_that_tenants_rooms() {
    for scope in scopes() {
        let state = state(Some(TENANT_B), scope.clone()).await;
        let all = configured(&state);
        assert_eq!(observers_of(&state, ROOM_B), all, "{scope:?}");
        assert!(observers_of(&state, ROOM_A).is_empty(), "{scope:?}");
    }
}

#[tokio::test]
async fn a_room_no_tenant_hosts_reaches_no_observer() {
    // The explicit scope even selects the orphan room.
    for owner in [TENANT_A, TENANT_B] {
        for scope in scopes() {
            let state = state(Some(owner), scope.clone()).await;
            assert!(
                observers_of(&state, ROOM_ORPHAN).is_empty(),
                "{owner} {scope:?}"
            );
        }
    }
}

#[tokio::test]
async fn observers_bound_to_no_tenant_see_no_room() {
    for scope in scopes() {
        let state = state(None, scope.clone()).await;
        assert_eq!(configured(&state).len(), 1);
        for jid in [ROOM_A, ROOM_B, ROOM_ORPHAN] {
            assert!(observers_of(&state, jid).is_empty(), "{jid} {scope:?}");
        }
    }
}

#[tokio::test]
async fn each_tenant_has_an_observer_of_its_own_for_its_own_rooms() {
    for scope in scopes() {
        let state = state_with_observer_per_tenant(scope.clone()).await;
        let a = room_observation_subscriptions(&state, &room(ROOM_A));
        let b = room_observation_subscriptions(&state, &room(ROOM_B));
        assert_eq!(a.len(), 1, "{scope:?}");
        assert_eq!(b.len(), 1, "{scope:?}");
        // Each room reaches the observer of its own tenant: the generation
        // tells them apart.
        assert_eq!(a[0].room, room(ROOM_A), "{scope:?}");
        assert_eq!(a[0].generation.get(), 1, "{scope:?}");
        assert_eq!(b[0].room, room(ROOM_B), "{scope:?}");
        assert_eq!(b[0].generation.get(), 2, "{scope:?}");
        // A room no tenant hosts still reaches nobody.
        assert!(
            room_observation_subscriptions(&state, &room(ROOM_ORPHAN)).is_empty(),
            "{scope:?}"
        );
    }
}

#[tokio::test]
async fn a_tenant_without_an_extension_runtime_has_no_observer_of_another() {
    // Tenant B runs no extensions: the observer of tenant A never falls back
    // to serving B's rooms.
    let state = websocket_state_with_tenants_and_extension_manager(
        &manifests(),
        manager(Some(TENANT_A), RoomObservationScope::AllHostedRooms, 1).await,
    )
    .await;
    assert_eq!(observers_of(&state, ROOM_A).len(), 1);
    assert!(observers_of(&state, ROOM_B).is_empty());
}
