//! Admission of a fresh room acceptance from the canonical policy state.
//!
//! The acceptance transaction calls [`managing_scope`] and, for a managed
//! room, [`admit_room_acceptance`] before it records anything it accepts.
//! The latter locks the scope's state row
//! `FOR SHARE` and reads the policy state under that lock, so the state it
//! decides from cannot change until the acceptance transaction ends: a
//! mutation of the scope waits for it, and an acceptance that starts after a
//! mutation committed reads the mutated state. Nothing outside PostgreSQL is
//! consulted.
//!
//! A room that no scope manages is not this authority's concern and keeps
//! its existing admission. A managed room is admitted only when its scope is
//! active under the current authority incarnation and policy version, that
//! incarnation, its restore epoch, the start of the PostgreSQL server
//! answering and the database it answers for are the ones the replica's
//! attachment verified, and the
//! sender's honoured affiliation allows the action. The decision also names
//! the audience: of the principals the acceptance would deliver to, project
//! for or notify, those whose honoured affiliation allows `Read`. The caller
//! accepts nothing for anyone else. A subject whose recorded affiliation is
//! `outcast` is refused whatever else is stored.
//!
//! Whose grants are honoured is decided by the replica's
//! [`PrincipalPolicy`] at this decision (ADR-0020 D1 and D8, gate G17): the
//! sender with the evidence of how its request arrived, and every named
//! recipient on the evidence of the stream each seat it holds in the room
//! was admitted under, or without stream evidence when it holds none. A
//! remote principal's grants
//! contribute nothing unless its domain is admitted under the S2S snapshot
//! the replica runs, and an owner or admin grant of a remote principal only
//! for a trusted home on a `pkix` stream. The witness names what the
//! sender was decided as.

use jid::BareJid;

use super::model::{AuthorityIncarnation, GrantGeneration, GrantOperationId, ScopeLifecycleId};
use super::policy::HostGrantAction;
use super::principal::{PrincipalEvidence, PrincipalPolicy, PrincipalWitness, SeatEvidence};
use super::restore::AuthorityBinding;

/// What an acceptance transaction is about to accept for a room.
#[derive(Clone, Copy, Debug)]
pub struct RoomAcceptance<'a> {
    pub room: &'a BareJid,
    /// The bare JID of the principal the acceptance is made for.
    pub sender: &'a BareJid,
    /// How the sender's request reached the acceptance.
    pub sender_evidence: PrincipalEvidence,
    /// The action the sender performs.
    pub action: HostGrantAction,
    /// The bare JID of every principal the acceptance names as a recipient:
    /// whoever it would deliver to, project an inbox row for or notify.
    pub audience: &'a [BareJid],
    /// The stream evidence of the remote occupants the replica seats in the
    /// room: a named recipient that holds a seat is decided on the evidence
    /// of each of its seats.
    pub seats: &'a dyn SeatEvidence,
    /// The served account domains and the S2S snapshot the replica runs.
    pub principals: &'a PrincipalPolicy,
    /// The authority the replica's attachment verified: its incarnation,
    /// restore epoch, PostgreSQL server start and database.
    pub binding: &'a AuthorityBinding,
}

/// The canonical state an admission was decided under. It is valid for the
/// transaction that holds the scope's guard, and for nothing after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmissionWitness {
    pub lifecycle: ScopeLifecycleId,
    pub incarnation: AuthorityIncarnation,
    pub generation: GrantGeneration,
    pub operation: GrantOperationId,
    /// What the sender was decided as: a served account, or a remote
    /// principal with its domain, stream evidence, D1 admission decision
    /// and trusted-home status under the snapshot the replica runs.
    pub sender: PrincipalWitness,
}

/// Why a managed room's acceptance is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionDenial {
    /// The scope is not active under the current incarnation and policy
    /// version, or its stored state cannot be read as valid.
    ScopeClosed,
    /// The authority incarnation, its restore epoch, the PostgreSQL server
    /// answering or its database is not the one this replica verified when
    /// it attached: a restore transition was made, or the database was
    /// restored, moved or restarted, since. The replica admits no managed
    /// room until it has passed the restore fence again.
    AuthorityChanged,
    /// The sender's honoured affiliation does not allow the action.
    SenderNotAdmitted,
}

/// The decision for the acceptance of a managed room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomAdmission {
    /// The sender is admitted. `audience` holds the named principals whose
    /// honoured affiliation allows `Read`, in the order they were named;
    /// nothing may be accepted for a principal outside it.
    Admitted {
        witness: AdmissionWitness,
        audience: Vec<BareJid>,
    },
    Denied(AdmissionDenial),
}
