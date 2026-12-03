//! The per-tenant stores an interpreted event acts on (ADR-0022).
//!
//! [`Deps`] used to carry one deployment-wide handle per store. A path now
//! asks for the store of the tenant the account or room it acts on is at; the
//! tenant comes from that address (the authenticated session's JID, a room
//! JID, a recipient account), never from request data.
//!
//! A handle set on `Deps` directly is an explicit override (unit fixtures
//! inject failing or in-memory stores that way) and wins. Production deps
//! leave them unset and resolve through [`WebSocketState`], so the default
//! tenant keeps the objects it shared before the storage switch and every
//! other tenant gets its own. Without either, a store is not wired.

use std::sync::Arc;

use jid::BareJid;
use kameo::actor::ActorRef;
use waddle_xmpp::inbox::storage::InboxStorage;
use waddle_xmpp::mam::MamStorage;
use waddle_xmpp::muc::room_registry_actor::RoomRegistryActor;
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::xep::xep0191::BlockingStorage;

use super::Deps;

/// A store a test fixture can declare not wired ([`Deps::unwired`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnwiredStore {
    Mam,
    Pending,
}

impl Deps<'_> {
    /// Whether a fixture declared `store` not wired. Always false outside
    /// tests.
    fn is_unwired(&self, store: UnwiredStore) -> bool {
        #[cfg(test)]
        {
            self.unwired.contains(&store)
        }
        #[cfg(not(test))]
        {
            let _ = store;
            false
        }
    }

    /// The archive of the tenant `account` is at.
    pub(crate) fn mam_of(&self, account: &BareJid) -> Option<Arc<dyn MamStorage>> {
        if self.is_unwired(UnwiredStore::Mam) {
            return None;
        }
        self.mam_storage.map(Arc::clone).or_else(|| {
            self.web_socket_state
                .map(|state| state.mam_storage_of(account))
        })
    }

    /// The inbox projection of the tenant `account` is at.
    pub(crate) fn inbox_of(&self, account: &BareJid) -> Option<Arc<dyn InboxStorage>> {
        self.inbox_storage.map(Arc::clone).or_else(|| {
            self.web_socket_state
                .map(|state| state.inbox_storage_of(account))
        })
    }

    /// The XEP-0191 blocklist storage of the tenant `account` is at.
    pub(crate) fn blocking_of(&self, account: &BareJid) -> Option<Arc<dyn BlockingStorage>> {
        self.blocking_storage.map(Arc::clone).or_else(|| {
            self.web_socket_state
                .map(|state| state.blocking_storage_of(account))
        })
    }

    /// The XEP-0160 pending-delivery storage of the tenant `account` is at.
    pub(crate) fn pending_of(&self, account: &BareJid) -> Option<Arc<dyn PendingDeliveryStorage>> {
        if self.is_unwired(UnwiredStore::Pending) {
            return None;
        }
        self.pending_delivery_storage.map(Arc::clone).or_else(|| {
            self.web_socket_state
                .map(|state| state.pending_delivery_storage_of(account))
        })
    }

    /// The MUC room registry of the tenant `room` is at.
    pub(crate) fn rooms_of(&self, room: &BareJid) -> Option<ActorRef<RoomRegistryActor>> {
        self.room_registry.cloned().or_else(|| {
            self.web_socket_state
                .map(|state| state.room_registry_of(room))
        })
    }
}
