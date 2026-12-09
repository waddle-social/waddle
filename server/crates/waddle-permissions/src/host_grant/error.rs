//! Failures of the host-grant model.

use thiserror::Error;

/// A refusal of a host-grant identity.
///
/// No variant carries a JID, a room or a Space identifier.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum HostGrantError {
    /// A Space is addressed by its service and a node no scope can enroll
    /// (empty, or past the authorization codec's limit).
    #[error("the scope key is not valid")]
    InvalidScopeKey,
}

impl HostGrantError {
    /// A stable name of the failure for logs and metrics.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::InvalidScopeKey => "invalid_scope_key",
        }
    }
}
