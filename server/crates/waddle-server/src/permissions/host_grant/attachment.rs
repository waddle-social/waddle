//! The replica's attachment to the host-grant store.
//!
//! The host-grant store only has a PostgreSQL implementation, which was
//! removed with the PostgreSQL backend, so no attachment can be verified and
//! every managed-room decision refuses. The types stay so the gate, fence and
//! acceptance surfaces keep their shape for a future store.

use std::sync::Arc;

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

/// Holds the replica's attachment; it never holds one.
#[derive(Debug, Default)]
pub struct HostGrantAttachmentGate;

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

    /// The seats the replica holds; it holds none.
    pub fn seat_evidence(&self) -> &dyn SeatEvidence {
        &NoSeats
    }

    /// Offer the seats of the replica. They are never consulted, so the
    /// offer is not kept.
    pub fn attach_seat_evidence(&self, _seats: Arc<dyn SeatEvidence>) -> bool {
        false
    }
}
