use thiserror::Error;
use waddle_xmpp::stream_management::persistence::SmPersistenceError;

use waddle_db::ingress_epoch::IngressSubstrateError;
use waddle_db::typed_entry::GuardedStoreWriterError;
use waddle_db::DatabaseError;

impl From<GuardedStoreWriterError> for DurableSmError {
    fn from(error: GuardedStoreWriterError) -> Self {
        match error {
            GuardedStoreWriterError::Database(error) => Self::Database(error),
            GuardedStoreWriterError::BoundsUnproven => Self::BoundsUnproven,
            GuardedStoreWriterError::EpochUnproven(error) => Self::EpochUnproven(error),
        }
    }
}

/// A failure of the durable session store that is not a decision about the
/// session. Returned before a commit is attempted, it means nothing changed.
#[derive(Debug, Error)]
pub enum DurableSmError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    /// A `sm_sessions` or `sm_unacked` row could not be encoded or decoded.
    #[error(transparent)]
    Rows(#[from] SmPersistenceError),
    #[error("durable SM session row has an invalid {field}")]
    CorruptRecord { field: &'static str },
    /// The retained frames do not cover the session's replay range.
    #[error("durable SM session retains {found} frames for a replay range of {expected}")]
    ReplayGap { expected: u64, found: u64 },
    #[error("the transaction's lock and statement bounds could not be installed")]
    BoundsUnproven,
    /// The session relations are epoch-guarded and the write could not prove
    /// the live protocol epoch: it is one this binary does not implement, or
    /// the connection is not the attested one.
    #[error("the durable SM write could not prove the live protocol epoch")]
    EpochUnproven(#[source] IngressSubstrateError),
    /// A clustered write named no claim, so nothing proves this node may
    /// write the session.
    #[error("a clustered durable SM write requires the session claim")]
    ClaimRequired,
    /// Sessions without a durable authority record could not be moved to
    /// offline storage.
    #[error(transparent)]
    LegacyDrain(#[from] Box<super::legacy_drain::LegacyDrainError>),
    #[error("durable SM does not support {operation}")]
    Unsupported { operation: &'static str },
}
