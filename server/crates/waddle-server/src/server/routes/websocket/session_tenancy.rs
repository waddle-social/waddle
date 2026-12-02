//! The stores a connection's session setup, resume and teardown act on, of
//! the tenant the session's account is at (ADR-0022).
//!
//! Each accessor resolves the tenant from the account or room address the
//! path handles (the authenticated session's JID, or the managed room's JID),
//! never from request data, and answers with that tenant's runtime object. A
//! tenant without services of its own shares the deployment's objects until
//! the storage switch, so the default tenant behaves as before; the
//! ingress-side stores fall back to the deployment's while they are unbound,
//! as [`WebSocketState::mam_storage_of`] does.

use std::sync::Arc;

use jid::BareJid;
use kameo::actor::ActorRef;
use waddle_xmpp::muc::room_registry_actor::RoomRegistryActor;
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::xep::xep0191::BlockingStorage;

use super::WebSocketState;
use crate::db::DatabasePool;

impl WebSocketState {
    /// The database of the tenant `account` is at.
    pub(crate) fn db_of(&self, account: &BareJid) -> Arc<DatabasePool> {
        self.runtime_of(account).map_or_else(
            || Arc::clone(&self.deps.app_state.db_pool),
            |runtime| Arc::clone(&runtime.db),
        )
    }

    /// The XEP-0160 offline store of the tenant `account` is at.
    pub(crate) fn pending_delivery_storage_of(
        &self,
        account: &BareJid,
    ) -> Arc<dyn PendingDeliveryStorage> {
        self.runtime_of(account)
            .and_then(|runtime| runtime.pending_delivery_storage())
            .unwrap_or_else(|| Arc::clone(&self.deps.protocol.pending_delivery_storage))
    }

    /// The XEP-0191 blocklist storage of the tenant `account` is at.
    pub(crate) fn blocking_storage_of(&self, account: &BareJid) -> Arc<dyn BlockingStorage> {
        self.runtime_of(account).map_or_else(
            || Arc::clone(&self.deps.protocol.blocking_storage),
            |runtime| runtime.blocking_storage(),
        )
    }

    /// The MUC room registry of the tenant `room` is at.
    pub(crate) fn room_registry_of(&self, room: &BareJid) -> ActorRef<RoomRegistryActor> {
        self.runtime_of(room).map_or_else(
            || self.deps.protocol.room_registry.clone(),
            |runtime| runtime.room_registry.clone(),
        )
    }
}
