//! The stream evidence of the remote occupants a replica seats.
//!
//! A decision that names a seated remote occupant reads it (ADR-0020 D8).

use std::sync::{Arc, OnceLock};

use super::principal::{NoSeats, SeatEvidence};

/// Holds the stream evidence of the remote occupants the replica seats.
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
