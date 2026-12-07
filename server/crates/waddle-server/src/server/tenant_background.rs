//! Stores that recovery sweeps, shutdown drains and extension commands reach
//! for a tenant (ADR-0022, slice 3).
//!
//! Complements [`super::tenant_sweeps`]: a sweep over every tenant's inbox
//! rows walks [`served_inbox_storages`], and a command that names its tenant
//! reads that tenant's PubSub store through [`pubsub_storage_for_tenant`].
//! Until the storage switch a tenant without services of its own answers
//! with the deployment's objects; a tenant that is not served has no PubSub
//! store.

use std::collections::HashSet;
use std::sync::Arc;

use waddle_broker_core::identity::TenantId;
use waddle_xmpp::inbox::storage::InboxStorage;
use waddle_xmpp::pubsub::PubSubStorage;

use crate::server::routes::websocket::WebSocketState;
use crate::server::AppState;

/// Each served tenant's inbox storage, one entry per distinct storage:
/// tenants still on the deployment's share one entry. Sorted by tenant.
/// Never empty: a process with no runtime bound yet sweeps the deployment's
/// storage.
pub(crate) fn served_inbox_storages(state: &WebSocketState) -> Vec<Arc<dyn InboxStorage>> {
    let mut ids = state.deps.app_state.tenant_runtimes.tenant_ids();
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        let Some(runtime) = state.deps.app_state.tenant_runtime(&id) else {
            continue;
        };
        if seen.insert(Arc::as_ptr(&runtime.inbox_storage).cast::<()>()) {
            out.push(Arc::clone(&runtime.inbox_storage));
        }
    }
    if out.is_empty() {
        out.push(Arc::clone(&state.deps.protocol.inbox_storage));
    }
    out
}

/// The PubSub storage of the tenant `tenant_id`, which a command or runtime
/// names: its own while it has services of its own, `deployment` (the
/// deployment's) while it is served on the deployment's objects, and
/// `deployment` for the default tenant with no runtime bound yet (its data is
/// the deployment's). `None` for any other tenant with no runtime: one a
/// reload removed, or never served. Nothing falls back to another tenant's
/// storage.
pub(crate) fn pubsub_storage_for_tenant(
    app_state: &AppState,
    tenant_id: &TenantId,
    deployment: &Arc<dyn PubSubStorage>,
) -> Option<Arc<dyn PubSubStorage>> {
    match app_state.tenant_runtime(tenant_id) {
        Some(runtime) if runtime.has_own_services() => Some(Arc::clone(&runtime.pubsub_storage)),
        Some(_) => Some(Arc::clone(deployment)),
        None if *tenant_id == app_state.tenant_resolver.fallback_tenant().tenant_id => {
            Some(Arc::clone(deployment))
        }
        None => None,
    }
}

/// The message stores one tenant's host-driven send interprets against.
/// A tenant on the deployment's objects holds the deployment's.
pub(crate) struct TenantInterpretStores {
    pub(crate) mam: Arc<dyn waddle_xmpp::mam::MamStorage>,
    pub(crate) inbox: Arc<dyn InboxStorage>,
    pub(crate) blocking: Arc<dyn waddle_xmpp::xep::xep0191::BlockingStorage>,
    pub(crate) pending: Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>,
}

impl TenantInterpretStores {
    /// The stores of `tenant`'s runtime.
    pub(crate) fn of_tenant(
        state: &WebSocketState,
        tenant: &crate::server::routes::websocket::tenancy::TenantContext,
    ) -> Self {
        let runtime = state.runtime_for(tenant);
        // A tenant on the deployment's objects answers with them.
        let own = runtime
            .as_ref()
            .filter(|runtime| runtime.has_own_services());
        let protocol = &state.deps.protocol;
        Self {
            mam: runtime
                .as_ref()
                .and_then(|runtime| runtime.mam_storage())
                .unwrap_or_else(|| Arc::clone(&protocol.mam_storage)),
            inbox: own.map_or_else(
                || Arc::clone(&protocol.inbox_storage),
                |runtime| Arc::clone(&runtime.inbox_storage),
            ),
            blocking: own.map_or_else(
                || Arc::clone(&protocol.blocking_storage),
                |runtime| runtime.blocking_storage(),
            ),
            pending: runtime
                .as_ref()
                .and_then(|runtime| runtime.pending_delivery_storage())
                .unwrap_or_else(|| Arc::clone(&protocol.pending_delivery_storage)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tenant_services::TenantServicesFactory;

    #[tokio::test]
    async fn a_tenant_with_its_own_services_is_swept_and_resolved_on_its_own_stores() {
        let state = crate::server::routes::websocket::tests::create_test_websocket_state().await;
        let tenant = state.default_tenant();

        let served = served_inbox_storages(&state);
        assert_eq!(served.len(), 1);
        assert!(Arc::ptr_eq(&served[0], &state.deps.protocol.inbox_storage));
        assert!(Arc::ptr_eq(
            &pubsub_storage_for_tenant(
                &state.deps.app_state,
                tenant.tenant_id(),
                &state.deps.protocol.pubsub_storage
            )
            .expect("the default tenant's storage"),
            &state.deps.protocol.pubsub_storage
        ));

        let dir = tempfile::tempdir().expect("tempdir");
        let factory = TenantServicesFactory::new(dir.path());
        state
            .deps
            .app_state
            .open_tenant_services(&factory, tenant.tenant_id())
            .await
            .expect("open tenant services");

        let served = served_inbox_storages(&state);
        assert_eq!(served.len(), 1);
        assert!(!Arc::ptr_eq(&served[0], &state.deps.protocol.inbox_storage));
        assert!(!Arc::ptr_eq(
            &pubsub_storage_for_tenant(
                &state.deps.app_state,
                tenant.tenant_id(),
                &state.deps.protocol.pubsub_storage
            )
            .expect("the default tenant's own storage"),
            &state.deps.protocol.pubsub_storage
        ));
        let stores = TenantInterpretStores::of_tenant(&state, &tenant);
        assert!(!Arc::ptr_eq(
            &stores.inbox,
            &state.deps.protocol.inbox_storage
        ));
        assert!(!Arc::ptr_eq(
            &stores.pending,
            &state.deps.protocol.pending_delivery_storage
        ));
    }
}
