use serde::Serialize;
use waddle_xmpp_client_ffi::{WaddleError, WaddleHomeServerInputError};

/// Stable, credential-free errors at the Flutter I/O boundary.
#[derive(Clone, Debug, Serialize, thiserror::Error)]
#[error("{message}")]
pub(crate) struct RuntimeError {
    pub(crate) code: &'static str,
    pub(crate) message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stanza_condition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stanza_text: Option<String>,
}

impl RuntimeError {
    pub(crate) fn invalid(message: &'static str) -> Self {
        Self {
            code: "invalid_request",
            message,
            stanza_condition: None,
            stanza_text: None,
        }
    }

    pub(crate) fn retired() -> Self {
        Self {
            code: "session_changed",
            message: "The client session changed",
            stanza_condition: None,
            stanza_text: None,
        }
    }

    pub(crate) fn quiescence() -> Self {
        Self {
            code: "close_unconfirmed",
            message: "The previous transport has not finished closing",
            stanza_condition: None,
            stanza_text: None,
        }
    }

    pub(crate) fn unavailable() -> Self {
        Self {
            code: "not_connected",
            message: "Connect before issuing client requests",
            stanza_condition: None,
            stanza_text: None,
        }
    }

    pub(crate) fn overflow() -> Self {
        Self {
            code: "resync_required",
            message: "The event consumer fell behind; reconnect and refresh history",
            stanza_condition: None,
            stanza_text: None,
        }
    }
}

impl From<WaddleError> for RuntimeError {
    fn from(error: WaddleError) -> Self {
        match error {
            WaddleError::NotConnected => Self {
                code: "not_connected",
                message: "The client is not connected",
                stanza_condition: None,
                stanza_text: None,
            },
            WaddleError::InvalidJid => Self {
                code: "invalid_jid",
                message: "A JID is invalid",
                stanza_condition: None,
                stanza_text: None,
            },
            WaddleError::InvalidArgument => Self {
                code: "invalid_argument",
                message: "An argument is invalid",
                stanza_condition: None,
                stanza_text: None,
            },
            WaddleError::InvalidSessionId => Self {
                code: "invalid_session_id",
                message: "The call session ID is invalid",
                stanza_condition: None,
                stanza_text: None,
            },
            WaddleError::Stanza { condition, text } => Self {
                code: "stanza_error",
                message: "The server refused the operation",
                stanza_condition: Some(condition),
                stanza_text: text,
            },
            WaddleError::MalformedResponse => Self {
                code: "malformed_response",
                message: "The server returned an invalid response",
                stanza_condition: None,
                stanza_text: None,
            },
            WaddleError::Transport => Self {
                code: "transport_error",
                message: "The transport failed",
                stanza_condition: None,
                stanza_text: None,
            },
            WaddleError::Timeout => Self {
                code: "timeout",
                message: "The operation timed out",
                stanza_condition: None,
                stanza_text: None,
            },
            WaddleError::UntrustedReply => Self {
                code: "untrusted_reply",
                message: "The server reply could not be trusted",
                stanza_condition: None,
                stanza_text: None,
            },
        }
    }
}

impl From<WaddleHomeServerInputError> for RuntimeError {
    fn from(error: WaddleHomeServerInputError) -> Self {
        let message = match error {
            WaddleHomeServerInputError::Empty => "Home server address cannot be empty",
            WaddleHomeServerInputError::InsecureScheme => {
                "Home server address must use HTTPS or omit the scheme"
            }
            WaddleHomeServerInputError::Invalid => "Home server address is invalid",
        };
        Self::invalid(message)
    }
}
