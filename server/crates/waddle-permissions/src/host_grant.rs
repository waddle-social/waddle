//! The host-grant model (ADR-0020 D5, D8): grant subjects, the principal
//! policy that decides whose grants are honoured, and the gate every surface
//! asks whether an enrolled scope manages a room or Space.
//!
//! The canonical grant store of enrolled scopes only had a PostgreSQL
//! implementation, which was removed with the PostgreSQL backend. No scope
//! can be enrolled, so [`HostGrantGate`] answers [`RoomGate::Unmanaged`] for
//! every room and every Space keeps its existing checks. What stays is what
//! runs without a store:
//!
//! - [`PrincipalPolicy`] is the replica's decision whose grants are honoured:
//!   the account domains it serves and the S2S snapshot it runs (ADR-0020 D1
//!   and D8, gate G17). A remote principal's grants contribute nothing unless
//!   its domain is admitted now, and its owner or admin grant only for a
//!   trusted home on a `pkix` stream.
//! - [`IssuancePolicy`] decides which accounts a privileged grant may be
//!   written for in the legacy stores.
//! - [`HostGrantAttachmentGate`] holds the stream evidence of the remote
//!   occupants the replica seats.
//!
//! Errors and log lines carry no JID, room or Space identifier.

mod attachment;
mod enrolled;
mod gate;
mod issuance;
mod marker;
mod model;
mod principal;
mod rate_limited;

pub use enrolled::{EnrolledScopes, Enrollment};
pub use gate::UnmanagedSpaceReplyGuard;

/// Authorization checked when a Space reply reaches the socket.
#[derive(Clone, Debug)]
pub enum SpaceReplyAuthority {
    Unmanaged(std::sync::Arc<UnmanagedSpaceReplyGuard>),
}

impl SpaceReplyAuthority {
    pub fn admit<R>(&self, send: impl FnOnce() -> R) -> Option<R> {
        match self {
            Self::Unmanaged(guard) => guard.admit(send),
        }
    }
}
pub use attachment::HostGrantAttachmentGate;
pub use gate::{HostGrantGate, HostGrantUnavailable, RoomGate};
pub use issuance::{IssuancePolicy, IssuanceRefusal, ServedAccountDomains, SubjectHome};
pub use marker::{HOST_GRANT_PROJECTION_DEFINITION, HOST_GRANT_PROJECTION_MARKER_RELATION};
pub use model::{
    AuthorityIncarnation, GrantGeneration, RoomAffiliation, ScopeLifecycleId,
    SpaceSubscriptionGrant, HOST_GRANT_POLICY_VERSION,
};
pub use principal::{
    named_evidence, FederationSnapshot, NoSeats, PrincipalEvidence, PrincipalPolicy,
    PrincipalWitness, RemoteRefusal, RemoteWitness, SeatEvidence, StreamEvidence,
};
pub use rate_limited::RateLimitedWarning;
