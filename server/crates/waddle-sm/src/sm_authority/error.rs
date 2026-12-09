use thiserror::Error;
use waddle_xmpp::stream_management::persistence::SmPersistenceError;

use waddle_db::DatabaseError;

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
