//! Connection Registry implementation.
//!
//! Tracks active XMPP connections by their full JID for message routing.

use crate::pending_delivery::SmSessionId;
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use dashmap::DashMap;
use jid::{BareJid, FullJid};
use tokio::sync::mpsc;
use tracing::{debug, info, instrument};

use crate::Stanza;

mod actor_outbound;
mod archive_dispatch;
mod binding;
mod binding_permit;
mod connections;
pub(super) mod endpoint;
mod live_resume;
mod local_io;
mod outbound;
mod presence;
mod resources;
mod sending;
mod state;
mod subscriptions;
mod write_interruption;

pub use actor_outbound::ActorOutboundStage;
pub use archive_dispatch::{ArchiveDispatchRefusal, ArchiveDispatchRefusalReason};
pub use binding::{ConnectionBindGuard, SocketCleanupState, SocketLifecycle, SocketLifecycleProbe};
pub use binding_permit::LocalBindingPermit;
pub use endpoint::{
    BindingAdmissionState, ProtectedSpaceEventEnqueue, SocketOutboundEndpoint, SocketOutboundFrame,
    SocketOutboundReceiver, SocketSpaceDeletion, SpaceDeletionSocketOutcome,
};
pub use live_resume::{LiveResumeControl, LocalResumeReply};
pub use local_io::{LocalIoRelinquishment, LocalIoRelinquishmentOutcome, LocalSocketIo};
pub use outbound::{
    BroadcastOutcome, ConnectionEntry, DeferredPendingFlushWakeups, DeliveryKind,
    ForceDetachInterruption, ForceDetachOfferError, ForceDetachOrigin, ForceDetachOutcome,
    ForceDetachRequest, LocalConnectionBindingId, OutboundStanza, OutboundWriteAcceptance,
    ProvisionalConnectionEntry, SendResult, TerminalOrderingRetryLease,
};
pub use sending::{
    PendingFlushCommitOutcome, PendingFlushCommitRejection, PendingFlushReservation,
    PendingFlushReserveError, StaleBinding, WriteAcceptanceEnqueueOutcome,
    WriteAcceptanceEnqueueRejection,
};
pub use state::PresenceState;
pub use write_interruption::SocketWriteInterruption;

/// Delivery to full JIDs no connection of this deployment can hold: the
/// occupants a local room seats from other servers.
///
/// The registry maps the full JIDs of local connections. A room's fan-out
/// names every occupant by its real JID, and an occupant at a domain this
/// deployment does not serve has no connection here. The deployment's
/// server-to-server routing takes such a stanza when it is one it carries,
/// and hands back every other, which is then undeliverable as before.
pub trait ForeignDelivery: Send + Sync {
    /// Whether [`Self::offer`] would take `stanza` for `recipient`.
    fn takes(&self, recipient: &FullJid, stanza: &Stanza) -> bool;

    /// Take `stanza` for `recipient` without waiting, or hand it back.
    /// Taking it is custody for transport only, not delivery.
    fn offer(&self, recipient: &FullJid, stanza: Stanza) -> Result<(), Box<Stanza>>;

    /// `room` stopped being open to occupants from other servers: those it
    /// seats are removed and told so, without waiting. By default nothing
    /// happens.
    fn close_room(&self, _room: &BareJid) {}
}

/// Registry for tracking active XMPP connections.
///
/// Thread-safe registry that maps full JIDs to connection entries.
/// Uses DashMap for concurrent access without explicit locking.
pub struct ConnectionRegistry {
    bind_slots: Arc<binding::BindSlots>,
    #[cfg(feature = "test-utils")]
    bind_pending_probes: DashMap<FullJid, tokio::sync::oneshot::Sender<()>>,
    /// Map of full JID to connection entry (includes sender and carbons status)
    connections: Arc<DashMap<FullJid, ConnectionEntry>>,
    /// Pending subscription stanzas for offline users (RFC 6121).
    pending_subscription_stanzas: DashMap<BareJid, Vec<Stanza>>,
    /// Per-resource presence state (show/status/priority) for probe responses.
    presence_states: Arc<DashMap<FullJid, PresenceState>>,
    /// Server start time used for XEP-0012 uptime responses.
    started_at: Instant,
    /// Reverse index from XEP-0198 SM stream id to its publishing full JID
    /// (ADR-0017 Phase 3 Slice 6). Replacement and teardown prune entries
    /// while holding the connection slot's exclusive guard. Lookups remain
    /// best-effort snapshots: the cross-node resume bridge must re-verify the
    /// connection's own SM id before requesting force-detach.
    sm_stream_owners: Arc<DashMap<SmSessionId, FullJid>>,
    /// Where stanzas for full JIDs no connection here can hold are offered,
    /// once the deployment routes to other servers.
    foreign: OnceLock<Arc<dyn ForeignDelivery>>,
    /// Canonical tenant bound to this connection registry when tenant-scoped.
    tenant_id: Option<waddle_broker_core::identity::TenantId>,
    /// The `tenant` metric label of this registry, fixed at its first
    /// connection change so a connection's `+1` and `-1` always land on the
    /// same series even if the served set changes in between.
    tenant_label: OnceLock<crate::telemetry::attributes::TenantLabel>,
}

impl ConnectionRegistry {
    /// Create a new connection registry.
    pub fn new() -> Self {
        Self::new_inner(None)
    }

    /// Create a new connection registry explicitly scoped to `tenant_id`.
    pub fn for_tenant(tenant_id: waddle_broker_core::identity::TenantId) -> Self {
        Self::new_inner(Some(tenant_id))
    }

    fn new_inner(tenant_id: Option<waddle_broker_core::identity::TenantId>) -> Self {
        info!("Creating connection registry");
        Self {
            bind_slots: Arc::new(DashMap::new()),
            #[cfg(feature = "test-utils")]
            bind_pending_probes: DashMap::new(),
            connections: Arc::new(DashMap::new()),
            pending_subscription_stanzas: DashMap::new(),
            presence_states: Arc::new(DashMap::new()),
            started_at: Instant::now(),
            sm_stream_owners: Arc::new(DashMap::new()),
            foreign: OnceLock::new(),
            tenant_id,
            tenant_label: OnceLock::new(),
        }
    }

    /// The bounded `tenant` metric label of this registry: its tenant id
    /// when that tenant is served, `unknown` otherwise.
    fn tenant_label(&self) -> crate::telemetry::attributes::TenantLabel {
        *self.tenant_label.get_or_init(|| {
            crate::telemetry::attributes::TenantLabel::of_optional(self.tenant_id.as_ref())
        })
    }

    /// Canonical tenant bound to this connection registry, if configured.
    pub fn tenant_id(&self) -> Option<&waddle_broker_core::identity::TenantId> {
        self.tenant_id.as_ref()
    }

    /// Offer stanzas for full JIDs that hold no connection here to
    /// `foreign`. Only the first delivery set is kept; the answer is
    /// whether this call set it.
    pub fn set_foreign_delivery(&self, foreign: Arc<dyn ForeignDelivery>) -> bool {
        self.foreign.set(foreign).is_ok()
    }

    /// Whether `stanza` for `recipient` is one the foreign delivery takes:
    /// `recipient` is then no local resource and never becomes one.
    pub fn foreign_takes(&self, recipient: &FullJid, stanza: &Stanza) -> bool {
        self.foreign
            .get()
            .is_some_and(|foreign| foreign.takes(recipient, stanza))
    }

    /// Offer `stanza` for `recipient` to the foreign delivery: `Ok` when
    /// it took the stanza, which is custody for transport only.
    pub fn offer_foreign(&self, recipient: &FullJid, stanza: Stanza) -> Result<(), Box<Stanza>> {
        match self.foreign.get() {
            Some(foreign) => foreign.offer(recipient, stanza),
            None => Err(Box::new(stanza)),
        }
    }

    /// Tell the foreign delivery that `room` stopped being open to
    /// occupants from other servers.
    pub fn close_foreign_room(&self, room: &BareJid) {
        if let Some(foreign) = self.foreign.get() {
            foreign.close_room(room);
        }
    }

    /// Prune under the connection's exclusive map guard, before releasing its
    /// slot. Otherwise a resumed same-JID successor could republish the same
    /// stream id before an old teardown removes its reverse mapping.
    fn remove_sm_stream_owner(
        sm_stream_owners: &DashMap<SmSessionId, FullJid>,
        jid: &FullJid,
        entry: &ConnectionEntry,
    ) {
        if let Some(stream_id) = entry.sm_stream_id() {
            sm_stream_owners.remove_if(&stream_id, |_, owner| owner == jid);
        }
    }

    /// Called while holding the connection slot's exclusive map guard.
    /// Presence must be cleared before a same-JID successor can publish it.
    fn remove_retired_presence(presence_states: &DashMap<FullJid, PresenceState>, jid: &FullJid) {
        presence_states.remove(jid);
    }

    /// Publish (or clear) the XEP-0198 SM stream id a connection owns,
    /// updating both the entry's own field and the registry-wide reverse
    /// index (ADR-0017 Phase 3 Slice 6). Supersedes bare
    /// `ConnectionEntry::set_sm_stream_id` at every call site so the two
    /// never drift apart.
    pub fn set_sm_stream_id(&self, jid: &FullJid, stream_id: Option<SmSessionId>) {
        let Some(entry) = self.connections.get_mut(jid) else {
            return;
        };
        Self::remove_sm_stream_owner(&self.sm_stream_owners, jid, &entry);
        entry.set_sm_stream_id(stream_id.clone());
        if let Some(stream_id) = stream_id {
            self.sm_stream_owners.insert(stream_id, jid.clone());
        }
    }

    /// Publish `generation` onto `jid`'s entry, owner-gated like the SM
    /// stream id: a racing same-FullJID replacement keeps its own (#1703).
    pub fn set_occupancy_session_if_owner(
        &self,
        jid: &FullJid,
        owner: &LocalConnectionBindingId,
        generation: waddle_xmpp_core::OccupancySessionGeneration,
    ) -> bool {
        let Some(entry) = self.connections.get(jid) else {
            return false;
        };
        if entry.binding_id() != *owner {
            return false;
        }
        if let Ok(mut guard) = entry.occupancy_session.lock() {
            *guard = Some(generation);
        }
        true
    }

    /// The live connection's occupancy generation for `jid`, when published.
    pub fn occupancy_session_of(
        &self,
        jid: &FullJid,
    ) -> Option<waddle_xmpp_core::OccupancySessionGeneration> {
        self.connections
            .get(jid)
            .and_then(|entry| entry.occupancy_session())
    }

    /// Publish an SM stream id only while `owner` still owns the full-JID
    /// slot. The exclusive connection guard serializes ownership checks and
    /// both indexes' updates against setters, replacement, and teardown.
    pub fn set_sm_stream_id_if_owner(
        &self,
        jid: &FullJid,
        owner: &LocalConnectionBindingId,
        stream_id: Option<SmSessionId>,
    ) -> bool {
        let Some(entry) = self.connections.get_mut(jid) else {
            return false;
        };
        if entry.binding_id() != *owner {
            return false;
        }
        Self::remove_sm_stream_owner(&self.sm_stream_owners, jid, &entry);
        entry.set_sm_stream_id(stream_id.clone());
        if let Some(stream_id) = stream_id {
            self.sm_stream_owners.insert(stream_id, jid.clone());
        }
        true
    }

    /// Look up which full JID currently publishes `stream_id`, if any
    /// (ADR-0017 Phase 3 Slice 6). **Best-effort**: a connection can change
    /// after this snapshot, so callers MUST re-verify the returned entry's
    /// `ConnectionEntry::sm_stream_id()` still equals `stream_id` before
    /// acting on it.
    pub fn sm_stream_owner(&self, stream_id: &SmSessionId) -> Option<FullJid> {
        self.sm_stream_owners
            .get(stream_id)
            .map(|entry| entry.value().clone())
    }

    /// Number of bare JIDs holding queued subscription stanzas for
    /// offline peers. Used by the server's `/debug/state-inventory`
    /// endpoint.
    pub fn pending_subscription_count(&self) -> usize {
        self.pending_subscription_stanzas.len()
    }

    /// Number of bare JIDs with tracked presence state. Used by the
    /// server's `/debug/state-inventory` endpoint.
    pub fn presence_state_count(&self) -> usize {
        self.presence_states.len()
    }
}

impl Default for ConnectionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ConnectionRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionRegistry")
            .field("connection_count", &self.connections.len())
            .finish()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod binding_permit_tests;
