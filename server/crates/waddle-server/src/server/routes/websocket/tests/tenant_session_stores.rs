//! A connection's session setup reads the stores of its own tenant
//! (ADR-0022): a tenant with its own services is served from its own
//! database, and a tenant on the shared objects behaves as before.

use super::super::session_init::load_blocklist_for_bind;
use super::{create_test_websocket_state, Arc, FullJid, WebSocketState};
use crate::server::tenant_services::TenantServicesFactory;

fn alice_of(state: &WebSocketState) -> FullJid {
    let domain = state.default_tenant().domain().to_owned();
    format!("alice@{domain}/phone").parse().expect("full jid")
}

fn same_object<T: ?Sized>(a: &Arc<T>, b: &Arc<T>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

#[tokio::test]
async fn a_tenant_on_the_shared_objects_is_served_by_the_deployment_stores() {
    let state = create_test_websocket_state().await;
    let bare = alice_of(&state).to_bare();
    assert!(Arc::ptr_eq(
        &state.db_of(&bare),
        &state.deps.app_state.db_pool
    ));
    assert!(same_object(
        &state.pending_delivery_storage_of(&bare),
        &state.deps.protocol.pending_delivery_storage
    ));
}

#[tokio::test]
async fn a_tenant_with_its_own_services_is_served_from_its_own_database() {
    let state = create_test_websocket_state().await;
    let alice = alice_of(&state);
    let bare = alice.to_bare();
    let dir = tempfile::tempdir().expect("tempdir");
    let factory = TenantServicesFactory::new(dir.path());
    let tenant_id = state.default_tenant().tenant_id().clone();
    state
        .deps
        .app_state
        .open_tenant_services(&factory, &tenant_id)
        .await
        .expect("open tenant services");
    let runtime = state.runtime_of(&bare).expect("runtime");
    assert!(runtime.has_own_services());

    // The session's database and offline store are the tenant's own.
    let db = state.db_of(&bare);
    assert!(Arc::ptr_eq(&db, &runtime.db));
    assert!(!Arc::ptr_eq(&db, &state.deps.app_state.db_pool));
    assert!(same_object(
        &state.pending_delivery_storage_of(&bare),
        &runtime
            .pending_delivery_storage()
            .expect("own offline store"),
    ));
    assert!(!same_object(
        &state.pending_delivery_storage_of(&bare),
        &state.deps.protocol.pending_delivery_storage
    ));

    // The bind-time blocklist is read from the tenant's database: a block
    // in it is seen, and one in the deployment's database is not.
    let shared_blocked: jid::Jid = "shared-only@elsewhere.example".parse().expect("jid");
    let tenant_blocked: jid::Jid = "tenant-only@elsewhere.example".parse().expect("jid");
    state
        .deps
        .app_state
        .db_pool
        .blocking_storage()
        .add_blocks(&bare, std::slice::from_ref(&shared_blocked))
        .await
        .expect("block in the shared database");
    runtime
        .db
        .blocking_storage()
        .add_blocks(&bare, std::slice::from_ref(&tenant_blocked))
        .await
        .expect("block in the tenant database");
    let blocklist = load_blocklist_for_bind(&state.db_of(&bare), &alice)
        .await
        .expect("blocklist");
    assert!(blocklist.contains_jid(&tenant_blocked));
    assert!(!blocklist.contains_jid(&shared_blocked));
    // The blocking storage accessor reads the same tenant database.
    let listed = state
        .blocking_storage_of(&bare)
        .list_blocked_jid_entries(&bare)
        .await
        .expect("list");
    assert_eq!(listed, vec![tenant_blocked]);
}
