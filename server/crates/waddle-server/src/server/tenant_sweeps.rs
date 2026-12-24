//! The stores background work reaches for a tenant (ADR-0022).
//!
//! A janitor, a recovery pass or a host adapter has no connection of its own,
//! so it finds the tenant from the account or room it handles, or from the
//! extension runtime that invoked it, and reads that tenant's stores through
//! its [`TenantRuntime`](crate::server::tenant_runtime::TenantRuntime). A
//! sweep over every tenant's rows walks [`served_pending_storages`]. Until
//! the storage switch a tenant without services of its own answers with the
//! deployment's objects, so a caller converted to these accessors behaves as
//! before for it. An address at no served tenant is handed the closed
//! runtime's stores, which refuse ([`WebSocketState::runtime_of`]).

use std::collections::HashSet;
use std::sync::Arc;

use jid::BareJid;
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::pubsub::PubSubStorage;
use waddle_xmpp::xep::xep0191::BlockingStorage;

use crate::db::DatabasePool;
use crate::server::routes::websocket::WebSocketState;

/// The XEP-0160 pending-delivery storage of the tenant `account` is at.
pub(crate) fn pending_storage_of(
    state: &WebSocketState,
    account: &BareJid,
) -> Arc<dyn PendingDeliveryStorage> {
    state
        .runtime_of(account)
        .and_then(|runtime| runtime.pending_delivery_storage())
        .unwrap_or_else(|| Arc::clone(&state.deps.protocol.pending_delivery_storage))
}

/// The XEP-0191 blocking storage of the tenant `account` is at.
pub(crate) fn blocking_storage_of(
    state: &WebSocketState,
    account: &BareJid,
) -> Arc<dyn BlockingStorage> {
    match state
        .runtime_of(account)
        .filter(|runtime| runtime.has_own_services())
    {
        Some(runtime) => runtime.blocking_storage(),
        None => Arc::clone(&state.deps.protocol.blocking_storage),
    }
}

/// The PubSub/PEP storage of the tenant `account` is at.
pub(crate) fn pubsub_storage_of(
    state: &WebSocketState,
    account: &BareJid,
) -> Arc<dyn PubSubStorage> {
    match state
        .runtime_of(account)
        .filter(|runtime| runtime.has_own_services())
    {
        Some(runtime) => Arc::clone(&runtime.pubsub_storage),
        None => Arc::clone(&state.deps.protocol.pubsub_storage),
    }
}

/// The database of the tenant `account` is at.
pub(crate) fn db_of(state: &WebSocketState, account: &BareJid) -> Arc<DatabasePool> {
    state.runtime_of(account).map_or_else(
        || Arc::clone(&state.deps.app_state.db_pool),
        |runtime| Arc::clone(&runtime.db),
    )
}

/// Each served tenant's pending-delivery storage, one entry per distinct
/// storage: tenants still on the deployment's share one entry, keyed by the
/// least of their ids. Sorted by tenant. Never empty: a process with no
/// runtime bound yet sweeps the deployment's storage under the default
/// tenant.
pub(crate) fn served_pending_storages(
    state: &WebSocketState,
) -> Vec<(TenantId, Arc<dyn PendingDeliveryStorage>)> {
    let mut ids = state.deps.app_state.tenant_runtimes.tenant_ids();
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        let Some(storage) = state
            .deps
            .app_state
            .tenant_runtime(&id)
            .and_then(|runtime| runtime.pending_delivery_storage())
        else {
            continue;
        };
        if seen.insert(Arc::as_ptr(&storage).cast::<()>()) {
            out.push((id, storage));
        }
    }
    if out.is_empty() {
        out.push((
            state.default_tenant().tenant_id().clone(),
            Arc::clone(&state.deps.protocol.pending_delivery_storage),
        ));
    }
    out
}

/// Each served tenant's database, one entry per distinct database: tenants
/// still on the deployment's share one. Never empty.
pub(crate) fn served_dbs(state: &WebSocketState) -> Vec<Arc<DatabasePool>> {
    let mut ids = state.deps.app_state.tenant_runtimes.tenant_ids();
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        let Some(runtime) = state.deps.app_state.tenant_runtime(&id) else {
            continue;
        };
        if seen.insert(Arc::as_ptr(&runtime.db)) {
            out.push(Arc::clone(&runtime.db));
        }
    }
    if out.is_empty() {
        out.push(Arc::clone(&state.deps.app_state.db_pool));
    }
    out
}

/// Each served tenant's PubSub storage, one entry per distinct storage:
/// tenants still on the deployment's share its entry. Never empty: a process
/// with no runtime bound yet sweeps the deployment's storage.
pub(crate) fn served_pubsub_storages(state: &WebSocketState) -> Vec<Arc<dyn PubSubStorage>> {
    let deployment = Arc::clone(&state.deps.protocol.pubsub_storage);
    let mut ids = state.deps.app_state.tenant_runtimes.tenant_ids();
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    seen.insert(Arc::as_ptr(&deployment).cast::<()>());
    out.push(deployment);
    for id in ids {
        let Some(runtime) = state.deps.app_state.tenant_runtime(&id) else {
            continue;
        };
        if !runtime.has_own_services() {
            continue;
        }
        let storage = Arc::clone(&runtime.pubsub_storage);
        if seen.insert(Arc::as_ptr(&storage).cast::<()>()) {
            out.push(storage);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tenant_services::TenantServicesFactory;
    use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId};
    use xmpp_parsers::message::Message;

    fn old_row(recipient: &BareJid) -> PendingRow {
        PendingRow {
            id: PendingRowId::fresh(),
            recipient: recipient.clone(),
            original_receipt_at: chrono::Utc::now() - chrono::Duration::days(400),
            payload: PendingPayload::Transient(Box::new(Message::new(Some(
                recipient.clone().into(),
            )))),
            flushed_in_session: None,
            outbound_sequence: None,
        }
    }

    #[tokio::test]
    async fn a_tenant_with_its_own_services_is_swept_and_read_from_its_own_database() {
        let state = crate::server::routes::websocket::tests::create_test_websocket_state().await;
        let tenant = state.default_tenant();
        let account: BareJid = format!("alice@{}", tenant.domain())
            .parse()
            .expect("account jid");

        // On the deployment's objects, the accessors answer with them.
        assert!(Arc::ptr_eq(
            &db_of(&state, &account),
            &state.deps.app_state.db_pool
        ));
        assert_eq!(served_pending_storages(&state).len(), 1);
        assert!(Arc::ptr_eq(
            &pending_storage_of(&state, &account),
            &state.deps.protocol.pending_delivery_storage
        ));

        let dir = tempfile::tempdir().expect("tempdir");
        let factory = TenantServicesFactory::new(dir.path());
        state
            .deps
            .app_state
            .open_tenant_services(&factory, tenant.tenant_id())
            .await
            .expect("open tenant services");

        assert!(!Arc::ptr_eq(
            &db_of(&state, &account),
            &state.deps.app_state.db_pool
        ));
        assert_eq!(served_dbs(&state).len(), 1);
        assert!(!Arc::ptr_eq(
            &pubsub_storage_of(&state, &account),
            &state.deps.protocol.pubsub_storage
        ));
        let own = pending_storage_of(&state, &account);
        assert!(!Arc::ptr_eq(
            &own,
            &state.deps.protocol.pending_delivery_storage
        ));
        let served = served_pending_storages(&state);
        assert_eq!(served.len(), 1);
        assert!(Arc::ptr_eq(&served[0].1, &own));

        // The claim sweep ages out the tenant's own expired row, and the
        // deployment's storage is no longer part of it.
        own.insert(old_row(&account)).await.expect("insert own row");
        state
            .deps
            .protocol
            .pending_delivery_storage
            .insert(old_row(&account))
            .await
            .expect("insert shared row");
        let mut recovery = crate::pending_delivery::PendingRecovery::default();
        crate::server::session_janitors::run_pending_delivery_claim_sweep(&state, 1, &mut recovery)
            .await;
        assert!(own
            .list_unclaimed_after(&account, None, 8)
            .await
            .expect("own rows")
            .is_empty());
        assert_eq!(
            state
                .deps
                .protocol
                .pending_delivery_storage
                .list_unclaimed_after(&account, None, 8)
                .await
                .expect("shared rows")
                .len(),
            1
        );
    }
}
