//! The stores a handler reads for the tenant it acts for (ADR-0022).
//!
//! A handler serves one authenticated session, so the tenant is the
//! session's: pass the session's bare JID (or an address the handler acts
//! for, such as a node owner or a managed room), never an address read from
//! the request. The tenant is found from that address's domain
//! ([`WebSocketState::runtime_of`]); an address at no served tenant (another
//! server's, or a tenant a reload removed) is no tenant's and is handed the
//! closed runtime's stores, which refuse every read and write.
//!
//! A tenant opened with its own services is served from them. A tenant still
//! on the deployment's objects (the default tenant, until the storage
//! switch) reads those objects directly, exactly what the handlers read
//! before; the archive goes through [`WebSocketState::mam_storage_of`].

use std::sync::Arc;

use jid::BareJid;
use waddle_xmpp::inbox::storage::InboxStorage;
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::pubsub::PubSubStorage;
use waddle_xmpp::push::PushSubscriptionStore;

use super::super::WebSocketState;
use crate::channel_space_links::ChannelSpaceLinkStore;
use crate::db::blocking::DatabaseBlockingStorage;
use crate::db::roster::DatabaseRosterStorage;
use crate::db::DatabasePool;
use crate::spaces_metadata::SpacesMetadataStore;
use crate::threads::storage::ThreadsStorage;

/// The runtime of the tenant `account` is at, when that tenant has its own
/// services. A tenant still on the deployment's objects reads those objects
/// directly: they are what its runtime would hand out.
fn own_runtime(
    state: &WebSocketState,
    account: &BareJid,
) -> Option<Arc<crate::server::tenant_runtime::TenantRuntime>> {
    state
        .runtime_of(account)
        .filter(|runtime| runtime.has_own_services())
}

/// The database of the tenant `account` is at.
pub(crate) fn db(state: &WebSocketState, account: &BareJid) -> Arc<DatabasePool> {
    own_runtime(state, account).map_or_else(
        || Arc::clone(&state.deps.app_state.db_pool),
        |runtime| Arc::clone(&runtime.db),
    )
}

/// The XEP-0191 blocking list storage of the tenant `account` is at.
pub(crate) fn blocking(state: &WebSocketState, account: &BareJid) -> DatabaseBlockingStorage {
    db(state, account).blocking_storage().clone()
}

/// The roster storage of the tenant `account` is at.
pub(crate) fn roster(state: &WebSocketState, account: &BareJid) -> DatabaseRosterStorage {
    db(state, account).roster_storage().clone()
}

/// The PubSub/PEP storage of the tenant `account` is at.
pub(crate) fn pubsub(state: &WebSocketState, account: &BareJid) -> Arc<dyn PubSubStorage> {
    own_runtime(state, account).map_or_else(
        || Arc::clone(&state.deps.protocol.pubsub_storage),
        |runtime| Arc::clone(&runtime.pubsub_storage),
    )
}

/// The inbox projection storage of the tenant `account` is at.
pub(crate) fn inbox(state: &WebSocketState, account: &BareJid) -> Arc<dyn InboxStorage> {
    own_runtime(state, account).map_or_else(
        || Arc::clone(&state.deps.protocol.inbox_storage),
        |runtime| Arc::clone(&runtime.inbox_storage),
    )
}

/// The threads storage of the tenant `account` is at.
pub(crate) fn threads(state: &WebSocketState, account: &BareJid) -> Arc<dyn ThreadsStorage> {
    state
        .runtime_of(account)
        .filter(|runtime| runtime.has_own_services())
        .and_then(|runtime| runtime.threads_storage())
        .unwrap_or_else(|| Arc::clone(&state.deps.protocol.threads_storage))
}

/// The XEP-0160 pending-delivery storage of the tenant `account` is at.
pub(crate) fn pending_delivery(
    state: &WebSocketState,
    account: &BareJid,
) -> Arc<dyn PendingDeliveryStorage> {
    state
        .runtime_of(account)
        .filter(|runtime| runtime.has_own_services())
        .and_then(|runtime| runtime.pending_delivery_storage())
        .unwrap_or_else(|| Arc::clone(&state.deps.protocol.pending_delivery_storage))
}

/// The XEP-0357 registration store of the tenant `account` is at.
pub(crate) fn push(state: &WebSocketState, account: &BareJid) -> Arc<dyn PushSubscriptionStore> {
    state
        .runtime_of(account)
        .filter(|runtime| runtime.has_own_services())
        .and_then(|runtime| runtime.push_store())
        .unwrap_or_else(|| Arc::clone(&state.deps.protocol.push_store))
}

/// The Spaces metadata storage of the tenant `account` is at.
pub(crate) fn spaces_metadata(
    state: &WebSocketState,
    account: &BareJid,
) -> Arc<dyn SpacesMetadataStore> {
    own_runtime(state, account).map_or_else(
        || Arc::clone(&state.deps.app_state.spaces_metadata_store),
        |runtime| Arc::clone(&runtime.spaces_metadata_store),
    )
}

/// The channel to Space link storage of the tenant `account` is at.
pub(crate) fn channel_space_links(
    state: &WebSocketState,
    account: &BareJid,
) -> Arc<dyn ChannelSpaceLinkStore> {
    own_runtime(state, account).map_or_else(
        || Arc::clone(&state.deps.app_state.channel_space_link_store),
        |runtime| Arc::clone(&runtime.channel_space_link_store),
    )
}

/// The MUC room registry of the tenant `account` is at.
pub(crate) fn room_registry(
    state: &WebSocketState,
    account: &BareJid,
) -> kameo::actor::ActorRef<waddle_xmpp::muc::room_registry_actor::RoomRegistryActor> {
    own_runtime(state, account).map_or_else(
        || state.deps.protocol.room_registry.clone(),
        |runtime| runtime.room_registry.clone(),
    )
}

/// The permission actor of the tenant `account` is at.
pub(crate) fn permission_actor(
    state: &WebSocketState,
    account: &BareJid,
) -> kameo::actor::ActorRef<crate::permissions::PermissionActor> {
    own_runtime(state, account).map_or_else(
        || state.deps.app_state.permission_actor.clone(),
        |runtime| runtime.permission_actor.clone(),
    )
}

/// The XEP-0313 archive of the tenant `account` is at.
pub(crate) fn mam(
    state: &WebSocketState,
    account: &BareJid,
) -> Arc<dyn waddle_xmpp::mam::MamStorage> {
    state.mam_storage_of(account)
}

/// The XEP-0191 blocking storage of the tenant `account` is at, as the
/// storage trait object the delivery paths take.
pub(crate) fn blocking_dyn(
    state: &WebSocketState,
    account: &BareJid,
) -> Arc<dyn waddle_xmpp::xep::xep0191::BlockingStorage> {
    own_runtime(state, account).map_or_else(
        || Arc::clone(&state.deps.protocol.blocking_storage),
        |runtime| runtime.blocking_storage(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::routes::websocket::tests::create_test_websocket_state;
    use crate::server::tenant_services::TenantServicesFactory;

    fn same<T: ?Sized, U: ?Sized>(a: &Arc<T>, b: &Arc<U>) -> bool {
        std::ptr::eq(Arc::as_ptr(a).cast::<()>(), Arc::as_ptr(b).cast::<()>())
    }

    #[tokio::test]
    async fn a_tenant_on_the_shared_objects_reads_the_deployments_stores() {
        let state = create_test_websocket_state().await;
        let account =
            BareJid::new(&format!("alice@{}", state.default_tenant().domain())).expect("jid");

        assert!(Arc::ptr_eq(
            &db(&state, &account),
            &state.deps.app_state.db_pool
        ));
        assert!(same(
            &pubsub(&state, &account),
            &state.deps.protocol.pubsub_storage
        ));
        assert!(same(
            &inbox(&state, &account),
            &state.deps.protocol.inbox_storage
        ));
        assert!(same(
            &push(&state, &account),
            &state.deps.protocol.push_store
        ));
    }

    #[tokio::test]
    async fn a_tenant_with_its_own_services_is_served_from_its_own_database() {
        let state = create_test_websocket_state().await;
        let account =
            BareJid::new(&format!("alice@{}", state.default_tenant().domain())).expect("jid");
        let tenant_id = state.default_tenant().tenant_id().clone();
        let dir = tempfile::tempdir().expect("tempdir");
        let factory = TenantServicesFactory::new(dir.path());
        state
            .deps
            .app_state
            .open_tenant_services(&factory, &tenant_id)
            .await
            .expect("open services");

        assert!(!Arc::ptr_eq(
            &db(&state, &account),
            &state.deps.app_state.db_pool
        ));
        assert!(!same(
            &pubsub(&state, &account),
            &state.deps.protocol.pubsub_storage
        ));
        assert!(!same(
            &inbox(&state, &account),
            &state.deps.protocol.inbox_storage
        ));
        assert!(!same(
            &threads(&state, &account),
            &state.deps.protocol.threads_storage
        ));
        assert!(!same(
            &pending_delivery(&state, &account),
            &state.deps.protocol.pending_delivery_storage
        ));
        assert!(!same(
            &push(&state, &account),
            &state.deps.protocol.push_store
        ));
        assert!(!same(
            &mam(&state, &account),
            &state.deps.protocol.mam_storage
        ));

        // A block written through the handler's accessor lands in the
        // tenant's database and is invisible to the deployment's.
        let blocked: jid::Jid = "spammer@example.com".parse().expect("jid");
        blocking(&state, &account)
            .add_blocks(&account, std::slice::from_ref(&blocked))
            .await
            .expect("block");
        let own = blocking(&state, &account)
            .load_blocklist(&account)
            .await
            .expect("own list");
        assert!(own.contains_jid(&blocked));
        let shared = state
            .deps
            .app_state
            .db_pool
            .blocking_storage()
            .load_blocklist(&account)
            .await
            .expect("shared list");
        assert!(!shared.contains_jid(&blocked));
    }
}
