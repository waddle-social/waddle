//! Room observer actors follow the tenants' extension runtimes at runtime: a
//! tenant that gains a runtime starts its observers, one that loses its
//! runtime stops them, and one whose runtime is rebuilt restarts them, while
//! every other tenant's observers keep running untouched.
#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::tenant_scoped_room_observers::{idle_manager, manager as observer_manager, manifests};
use waddle_broker_core::identity::TenantId;
use waddle_extensions::{ExtensionManager, RoomObservationScope};
use waddle_server::test_support::{
    replace_tenant_extension_manager, running_room_observers, start_room_observers,
    websocket_state_with_tenant_extension_managers, WebSocketState,
};

const TENANT_A: &str = "example.com";
const TENANT_B: &str = "tenantb.test";

fn tenant(id: &str) -> TenantId {
    TenantId::parse(id).expect("tenant id")
}

async fn manager(owner: &str, generation: u64) -> Arc<ExtensionManager> {
    observer_manager(
        Some(owner),
        RoomObservationScope::AllHostedRooms,
        generation,
    )
    .await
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
    let idle = idle_manager(TENANT_B).await;
    replace_tenant_extension_manager(&state, &tenant(TENANT_B), Some(idle)).await;
    // The change is applied once tenant A's observer survives a pass that
    // also saw tenant B's idle runtime.
    replace_tenant_extension_manager(&state, &tenant(TENANT_A), Some(manager(TENANT_A, 3).await))
        .await;
    running_becomes(&state, expected(&[(TENANT_A, vec![3])])).await;
}
