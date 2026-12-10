use jid::FullJid;
use thiserror::Error;
use uuid::Uuid;
use waddle_xmpp::auth::AuthenticatedPrincipalRef;
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::persistence::{
    PersistedDetachedAppend, PersistedIngressAppend, PersistedSession, PersistedUnackedStanza,
    SmAckWindow, SmAcknowledgementMode,
};
use waddle_xmpp::stream_management::SmIngressAppendKey;
use waddle_xmpp::tombstone::TombstoneTarget;
use waddle_xmpp_core::OccupancySessionGeneration;

use super::frontier::ExposureFrontier;

/// A database capture's opaque generation and revision, bound to its identity.
#[derive(Clone, Debug)]
pub struct Revision {
    pub(super) stream: SmSessionId,
    pub(super) generation: Uuid,
    pub(super) value: i64,
    pub(super) principal: AuthenticatedPrincipalRef,
    pub(super) jid: FullJid,
    pub(super) occupancy: OccupancySessionGeneration,
}

impl Revision {
    pub fn stream(&self) -> &SmSessionId {
        &self.stream
    }

    pub fn generation(&self) -> Uuid {
        self.generation
    }

    pub fn value(&self) -> i64 {
        self.value
    }
}

/// State and revision read together under the database stream gate.
pub struct Capture {
    pub revision: Revision,
    pub principal: AuthenticatedPrincipalRef,
    pub session: PersistedSession,
    pub unacked: Vec<PersistedUnackedStanza>,
    /// Captured under the same gate as the session, queue and revision.
    pub frontier: ExposureFrontier,
}

/// An immutable operation. The caller retains it, including its UUID, until an
/// uncertain commit has been positively reconciled.
pub struct Request<'a> {
    pub id: Uuid,
    pub mutation: Mutation<'a>,
}

/// Supported transaction bodies. New-delivery admission requires a source and
/// recipient fence and is rejected here until that fence can be composed.
pub enum Mutation<'a> {
    Create {
        generation: Uuid,
        principal: &'a AuthenticatedPrincipalRef,
        session: &'a PersistedSession,
        unacked: &'a [PersistedUnackedStanza],
        drained: &'a [PersistedIngressAppend],
    },
    Snapshot {
        revision: &'a Revision,
        session: &'a PersistedSession,
        unacked: &'a [PersistedUnackedStanza],
        drained: &'a [PersistedIngressAppend],
    },
    Append {
        revision: &'a Revision,
        append: &'a PersistedDetachedAppend,
    },
    /// Record the next retained ordinal as authorized for a write attempt.
    /// This is not proof of socket ownership, an actual write or peer receipt.
    Expose {
        revision: &'a Revision,
        ordinal: u64,
    },
    Acknowledge {
        revision: &'a Revision,
        h: u32,
        mode: SmAcknowledgementMode,
    },
    /// Refused until exact downstream settlement evidence can be supplied.
    ConfirmAcknowledgement {
        revision: &'a Revision,
        window: SmAckWindow,
    },
    /// Refused until durable tombstone terminal evidence fences future frames.
    Tombstone {
        revision: &'a Revision,
        target: &'a TombstoneTarget,
        through: chrono::DateTime<chrono::Utc>,
        sequences: &'a [u32],
    },
    /// Refused until exact custody settlement proof can be supplied.
    Prune {
        revision: &'a Revision,
        sequences: &'a [u32],
    },
    Retire {
        revision: &'a Revision,
    },
}

impl Mutation<'_> {
    pub(super) fn stream(&self) -> &SmSessionId {
        match self {
            Self::Create { session, .. } => &session.stream_id,
            Self::Snapshot { revision, .. }
            | Self::Append { revision, .. }
            | Self::Expose { revision, .. }
            | Self::Acknowledge { revision, .. }
            | Self::ConfirmAcknowledgement { revision, .. }
            | Self::Tombstone { revision, .. }
            | Self::Prune { revision, .. }
            | Self::Retire { revision } => &revision.stream,
        }
    }

    pub(super) fn generation(&self) -> Uuid {
        match self {
            Self::Create { generation, .. } => *generation,
            Self::Snapshot { revision, .. }
            | Self::Append { revision, .. }
            | Self::Expose { revision, .. }
            | Self::Acknowledge { revision, .. }
            | Self::ConfirmAcknowledgement { revision, .. }
            | Self::Tombstone { revision, .. }
            | Self::Prune { revision, .. }
            | Self::Retire { revision } => revision.generation,
        }
    }
}

/// A [`Request`] copied out of its borrows, so a writer command can carry it.
pub(super) struct OwnedRequest {
    id: Uuid,
    mutation: OwnedMutation,
}

enum OwnedMutation {
    Create {
        generation: Uuid,
        principal: AuthenticatedPrincipalRef,
        session: Box<PersistedSession>,
        unacked: Vec<PersistedUnackedStanza>,
        drained: Vec<PersistedIngressAppend>,
    },
    Snapshot {
        revision: Revision,
        session: Box<PersistedSession>,
        unacked: Vec<PersistedUnackedStanza>,
        drained: Vec<PersistedIngressAppend>,
    },
    Append {
        revision: Revision,
        append: Box<PersistedDetachedAppend>,
    },
    Expose {
        revision: Revision,
        ordinal: u64,
    },
    Acknowledge {
        revision: Revision,
        h: u32,
        mode: SmAcknowledgementMode,
    },
    /// Confirm, tombstone and prune are refused identically before they
    /// touch a row, so only their identity is carried.
    Refused {
        revision: Revision,
    },
    Retire {
        revision: Revision,
    },
}

impl OwnedRequest {
    pub(super) fn new(request: &Request<'_>) -> Self {
        let mutation = match &request.mutation {
            Mutation::Create {
                generation,
                principal,
                session,
                unacked,
                drained,
            } => OwnedMutation::Create {
                generation: *generation,
                principal: (*principal).clone(),
                session: Box::new((*session).clone()),
                unacked: unacked.to_vec(),
                drained: drained.to_vec(),
            },
            Mutation::Snapshot {
                revision,
                session,
                unacked,
                drained,
            } => OwnedMutation::Snapshot {
                revision: (*revision).clone(),
                session: Box::new((*session).clone()),
                unacked: unacked.to_vec(),
                drained: drained.to_vec(),
            },
            Mutation::Append { revision, append } => OwnedMutation::Append {
                revision: (*revision).clone(),
                append: Box::new((*append).clone()),
            },
            Mutation::Expose { revision, ordinal } => OwnedMutation::Expose {
                revision: (*revision).clone(),
                ordinal: *ordinal,
            },
            Mutation::Acknowledge { revision, h, mode } => OwnedMutation::Acknowledge {
                revision: (*revision).clone(),
                h: *h,
                mode: *mode,
            },
            Mutation::ConfirmAcknowledgement { revision, .. }
            | Mutation::Tombstone { revision, .. }
            | Mutation::Prune { revision, .. } => OwnedMutation::Refused {
                revision: (*revision).clone(),
            },
            Mutation::Retire { revision } => OwnedMutation::Retire {
                revision: (*revision).clone(),
            },
        };
        Self {
            id: request.id,
            mutation,
        }
    }

    pub(super) fn request(&self) -> Request<'_> {
        let mutation = match &self.mutation {
            OwnedMutation::Create {
                generation,
                principal,
                session,
                unacked,
                drained,
            } => Mutation::Create {
                generation: *generation,
                principal,
                session,
                unacked,
                drained,
            },
            OwnedMutation::Snapshot {
                revision,
                session,
                unacked,
                drained,
            } => Mutation::Snapshot {
                revision,
                session,
                unacked,
                drained,
            },
            OwnedMutation::Append { revision, append } => Mutation::Append { revision, append },
            OwnedMutation::Expose { revision, ordinal } => Mutation::Expose {
                revision,
                ordinal: *ordinal,
            },
            OwnedMutation::Acknowledge { revision, h, mode } => Mutation::Acknowledge {
                revision,
                h: *h,
                mode: *mode,
            },
            OwnedMutation::Refused { revision } => Mutation::Prune {
                revision,
                sequences: &[],
            },
            OwnedMutation::Retire { revision } => Mutation::Retire { revision },
        };
        Request {
            id: self.id,
            mutation,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyResult {
    /// The revision after this operation committed.
    pub revision: i64,
    pub effect: Effect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Snapshot { withheld: Vec<SmIngressAppendKey> },
    Appended,
    AlreadyAllocated { accepting_stream: SmSessionId },
    Exposed { ordinal: u64 },
    Acknowledged,
    Retired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readback {
    Applied(ApplyResult),
    Unconfirmed,
}

#[derive(Debug, Error)]
pub enum RevisionError {
    #[error("operation ID was nil or reused with different input")]
    OperationIdentity,
    #[error("session identity or generation does not match")]
    GenerationChanged,
    #[error("session generation is terminal")]
    Terminal,
    #[error("session revision is stale")]
    StaleRevision,
    #[error("session revision is exhausted")]
    RevisionExhausted,
    #[error("the nonwrapping SM ordinal is exhausted")]
    OrdinalExhausted,
    #[error("exposure must identify the next retained ordinal")]
    InvalidExposure,
    #[error("acknowledgement exceeds the exposed frontier")]
    AcknowledgementBeyondExposure,
    #[error("an earlier acknowledgement with the same wrapping window is unsettled")]
    AcknowledgementWindowConflict,
    #[error("operation requires an unsupported authority or ledger mode")]
    Unsupported,
    #[error("session still has replay or pending custody")]
    OutstandingCustody,
    #[error("session data is invalid or inconsistent")]
    InvalidInput,
    #[error("revisioned SM storage failed: {0}")]
    Storage(String),
}

pub(super) fn storage(error: impl std::fmt::Display) -> RevisionError {
    RevisionError::Storage(error.to_string())
}
