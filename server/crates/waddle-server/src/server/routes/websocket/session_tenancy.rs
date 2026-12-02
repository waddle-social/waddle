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

use jid::BareJid;
use kameo::actor::ActorRef;
use waddle_xmpp::muc::room_registry_actor::RoomRegistryActor;

use super::WebSocketState;

impl WebSocketState {
    /// The MUC room registry of the tenant `room` is at.
    pub(crate) fn room_registry_of(&self, room: &BareJid) -> ActorRef<RoomRegistryActor> {
        self.runtime_of(room).map_or_else(
            || self.deps.protocol.room_registry.clone(),
            |runtime| runtime.room_registry.clone(),
        )
    }
}
