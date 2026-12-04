//! Room observer actors follow the tenants' extension runtimes at runtime: a
//! tenant that gains a runtime starts its observers, one that loses its
//! runtime stops them, and one whose runtime is rebuilt restarts them, while
//! every other tenant's observers keep running untouched.
#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use waddle_broker_core::identity::TenantId;
use waddle_extensions::types::ExtensionCapability;
use waddle_extensions::{
    ExtensionConfig, ExtensionManager, ExtensionModuleConfig, ObservationGeneration,
    RoomObservationConfig, RoomObservationScope,
};
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::test_support::{
    replace_tenant_extension_manager, running_room_observers, start_room_observers,
    websocket_state_with_tenant_extension_managers, WebSocketState,
};

const TENANT_A: &str = "example.com";
const TENANT_B: &str = "tenantb.test";

fn tenant(id: &str) -> TenantId {
    TenantId::parse(id).expect("tenant id")
}

fn manifests() -> Vec<TenantManifestSpec> {
    [TENANT_A, TENANT_B]
        .into_iter()
        .map(|tenant_id| TenantManifestSpec {
            tenant_id: tenant_id.to_owned(),
            openfga_store_id: None,
            openfga_model_id: None,
            owners: Vec::new(),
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

/// The fixture component declares the manifest id `message-hook-fixture`,
/// which a module's configured name must match, so a manager loads one
/// observer.
fn observer_module(scope: RoomObservationScope, generation: u64) -> ExtensionModuleConfig {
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
async fn manager(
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

async fn manager(owner: &str, generation: u64) -> Arc<ExtensionManager> {
    let manager = ExtensionManager::from_config(ExtensionConfig {
        enabled: true,
        modules: vec![observer_module(
            RoomObservationScope::AllHostedRooms,
            generation,
        )],
        ..Default::default()
    })
    .await
    .expect("observer manager");
    Arc::new(manager.with_tenant_id(tenant(owner)))
}

/// A started server where tenant A runs an observer of generation 1 and
/// tenant B is served without any extension runtime.
async fn started() -> Arc<WebSocketState> {
    let state = websocket_state_with_tenant_extension_managers(
        &manifests(),
        manager(TENANT_A, 1).await,
        Vec::new(),
    )
    .await;
    start_room_observers(&state).await;
    state
}

fn expected(running: &[(&str, Vec<u64>)]) -> BTreeMap<TenantId, Vec<u64>> {
    running
        .iter()
        .map(|(id, generations)| (tenant(id), generations.clone()))
        .collect()
}

/// Wait for the follower task, which reacts to a runtime change
/// asynchronously, to bring the running observers to `want`.
async fn running_becomes(state: &WebSocketState, want: BTreeMap<TenantId, Vec<u64>>) {
    for _ in 0..200 {
        if running_room_observers(state) == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(running_room_observers(state), want);
}

#[tokio::test]
async fn startup_runs_the_observers_of_tenants_that_have_a_runtime() {
    let state = started().await;
    assert_eq!(
        running_room_observers(&state),
        expected(&[(TENANT_A, vec![1])])
    );
}

#[tokio::test]
async fn a_tenant_that_gains_a_runtime_starts_its_observer_and_no_other() {
    let state = started().await;
    replace_tenant_extension_manager(&state, &tenant(TENANT_B), Some(manager(TENANT_B, 5).await))
        .await;
    running_becomes(
        &state,
        expected(&[(TENANT_A, vec![1]), (TENANT_B, vec![5])]),
    )
    .await;
}

#[tokio::test]
async fn a_tenant_that_loses_its_runtime_stops_its_observer_and_no_other() {
    let state = started().await;
    replace_tenant_extension_manager(&state, &tenant(TENANT_B), Some(manager(TENANT_B, 5).await))
        .await;
    running_becomes(
        &state,
        expected(&[(TENANT_A, vec![1]), (TENANT_B, vec![5])]),
    )
    .await;
    replace_tenant_extension_manager(&state, &tenant(TENANT_B), None).await;
    running_becomes(&state, expected(&[(TENANT_A, vec![1])])).await;
}

#[tokio::test]
async fn a_rebuilt_runtime_restarts_its_tenants_observer_alone() {
    let state = started().await;
    replace_tenant_extension_manager(&state, &tenant(TENANT_B), Some(manager(TENANT_B, 5).await))
        .await;
    running_becomes(
        &state,
        expected(&[(TENANT_A, vec![1]), (TENANT_B, vec![5])]),
    )
    .await;
    replace_tenant_extension_manager(&state, &tenant(TENANT_A), Some(manager(TENANT_A, 2).await))
        .await;
    running_becomes(
        &state,
        expected(&[(TENANT_A, vec![2]), (TENANT_B, vec![5])]),
    )
    .await;
}

#[tokio::test]
async fn a_runtime_with_no_observer_runs_no_actor() {
    let state = started().await;
    let idle = Arc::new(
        ExtensionManager::from_config(ExtensionConfig {
            enabled: true,
            modules: Vec::new(),
            ..Default::default()
        })
        .await
        .expect("idle manager")
        .with_tenant_id(tenant(TENANT_B)),
    );
    replace_tenant_extension_manager(&state, &tenant(TENANT_B), Some(idle)).await;
    // The change is applied once tenant A's observer survives a pass that
    // also saw tenant B's idle runtime.
    replace_tenant_extension_manager(&state, &tenant(TENANT_A), Some(manager(TENANT_A, 3).await))
        .await;
    running_becomes(&state, expected(&[(TENANT_A, vec![3])])).await;
}
