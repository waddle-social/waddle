//! The replica's attachment to the host-grant store.
//!
//! The host-grant store only has a PostgreSQL implementation, which was
//! removed with the PostgreSQL backend, so no attachment can be verified and
//! every managed-room decision refuses. The types stay so the gate, fence and
//! acceptance surfaces keep their shape for a future store.
//!
//! The gate still holds the stream evidence of the remote occupants the
//! replica seats: a decision that names a seated remote occupant reads it
//! whether or not a store is attached (ADR-0020 D8).

use std::sync::{Arc, OnceLock};

use jid::BareJid;

use super::principal::{NoSeats, PrincipalPolicy, SeatEvidence};
use super::restore::AuthorityBinding;

/// A verified attachment. It is uninhabited: no store can verify one.
#[derive(Debug, Clone)]
pub enum HostGrantAttachment {}

impl HostGrantAttachment {
    /// The principals the attachment was verified for.
    pub fn principals(&self) -> &PrincipalPolicy {
        match *self {}
    }

    /// The account domains the attachment was verified for.
    pub fn served(&self) -> &super::issuance::ServedAccountDomains {
        match *self {}
    }

    /// The authority binding the attachment was verified against.
    pub fn binding(&self) -> &AuthorityBinding {
        match *self {}
    }
}

/// Holds the replica's attachment, which it never holds, and the stream
/// evidence of the remote occupants it seats.
#[derive(Default)]
pub struct HostGrantAttachmentGate {
    /// The stream evidence of the remote occupants this replica seats, once
    /// its S2S router is attached.
    seats: OnceLock<Arc<dyn SeatEvidence>>,
}

impl std::fmt::Debug for HostGrantAttachmentGate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostGrantAttachmentGate")
            .field("seats", &self.seats.get().is_some())
            .finish()
    }
}

impl HostGrantAttachmentGate {
    /// Offer an attachment. None can exist, so this is never reached.
    pub fn attach(&self, attachment: HostGrantAttachment) -> bool {
        match attachment {}
    }

    /// The attachment whose last verification stands.
    pub fn verified_attachment(&self) -> Option<HostGrantAttachment> {
        None
    }

    /// The attachment held now, verified or not.
    pub fn current(&self) -> Option<HostGrantAttachment> {
        None
    }

    /// Record that the authority changed.
    pub fn authority_changed(&self) {}

    /// Whether the replica refuses a room no scope manages. Nothing is
    /// enrolled without a store, so none is refused.
    pub async fn refuses_unmanaged(&self, _room: &BareJid) -> bool {
        false
    }

    /// The stream evidence of the remote occupants this replica seats.
    pub fn seat_evidence(&self) -> &dyn SeatEvidence {
        match self.seats.get() {
            Some(seats) => seats.as_ref(),
            None => &NoSeats,
        }
    }

    /// Hold the stream evidence of the remote occupants this replica seats.
    /// The first source stays; the answer is whether this call attached it.
    /// A replica without one seats no remote occupant.
    pub fn attach_seat_evidence(&self, seats: Arc<dyn SeatEvidence>) -> bool {
        self.seats.set(seats).is_ok()
    }
}
