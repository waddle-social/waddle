//! Signed attribution and the persistence port for revoked join credentials.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::call::{CallBindingId, CallId, Identity};
use crate::token::Jti;

/// A full SHA-256 digest, encoded as lowercase hex in LiveKit attributes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct JtiHash(String);

impl JtiHash {
    pub fn of(jti: &Jti) -> Self {
        use std::fmt::Write as _;

        let mut hash = String::with_capacity(64);
        for byte in Sha256::digest(jti.as_str().as_bytes()) {
            let _ = write!(hash, "{byte:02x}");
        }
        Self(hash)
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        (value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        .then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RevokedJoinToken {
    pub jti_hash: JtiHash,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RevokedTokenBatch {
    pub call_id: CallId,
    pub binding_id: CallBindingId,
    pub identity: Identity,
    pub tokens: Vec<RevokedJoinToken>,
}

/// Hand off to the owning tenant's asynchronous writer. The receipt is
/// marked true after commit, or closed if the owner shuts down.
pub trait RevokedTokenSink: Send + Sync {
    fn submit(&self, batch: RevokedTokenBatch) -> Option<watch::Receiver<bool>>;
}
