//! Failures of the remote-space verbs.

use thiserror::Error;

use crate::error::ClientError;

/// Why a remote-space verb failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RemoteSpaceError {
    /// The text is not the domain of a server.
    #[error("`{input}` is not a server domain")]
    InvalidDomain {
        /// What the user typed, for display.
        input: String,
    },
    /// A request failed or was refused.
    #[error(transparent)]
    Client(#[from] ClientError),
}
