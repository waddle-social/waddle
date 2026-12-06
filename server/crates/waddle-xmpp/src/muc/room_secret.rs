//! XEP-0045 room passwords (§7.2.1, §10.1.2).
//!
//! The owner's `muc#roomconfig_roomsecret` is stored only as an Argon2id
//! PHC hash ([`RoomSecretHash`]); the cleartext lives no longer than the
//! request that carries it ([`RoomPassword`]). Neither type prints its
//! contents.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::Zeroizing;

/// A cleartext room password as an owner configures it or a joiner supplies
/// it. Debug output is redacted and the memory is wiped on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct RoomPassword(Zeroizing<String>);

impl RoomPassword {
    /// Wrap a supplied password. A blank password is not a password
    /// (XEP-0045 §10.1.3: a blank secret is a `<not-acceptable/>` policy
    /// violation), so it yields `None`.
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        if value.trim().is_empty() {
            None
        } else {
            Some(Self(Zeroizing::new(value)))
        }
    }

    fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl std::fmt::Debug for RoomPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RoomPassword(<redacted>)")
    }
}

/// Why a room password could not be hashed.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("failed to hash the room password")]
pub struct RoomSecretHashError;

/// The stored form of a room's password: an Argon2id PHC string.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomSecretHash(String);

impl RoomSecretHash {
    /// Hash `password` with a fresh random salt.
    pub fn hash(password: &RoomPassword) -> Result<Self, RoomSecretHashError> {
        let salt = SaltString::generate(&mut OsRng);
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|hash| Self(hash.to_string()))
            .map_err(|_| RoomSecretHashError)
    }

    /// [`Self::hash`] on a blocking thread: Argon2 is memory-hard and must
    /// not hold an executor thread.
    pub async fn hash_off_thread(password: RoomPassword) -> Result<Self, RoomSecretHashError> {
        tokio::task::spawn_blocking(move || Self::hash(&password))
            .await
            .map_err(|_| RoomSecretHashError)?
    }

    /// Read back a stored PHC string; `None` when it is not one.
    pub fn from_stored(stored: impl Into<String>) -> Option<Self> {
        let stored = stored.into();
        PasswordHash::new(&stored).ok()?;
        Some(Self(stored))
    }

    /// The PHC string to persist.
    pub fn as_stored(&self) -> &str {
        &self.0
    }

    /// Whether `candidate` is the password this hash was made from. The
    /// digest comparison is constant-time.
    pub fn verify(&self, candidate: &RoomPassword) -> bool {
        PasswordHash::new(&self.0).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(candidate.as_bytes(), &hash)
                .is_ok()
        })
    }
}

impl std::fmt::Debug for RoomSecretHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RoomSecretHash(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_passwords_are_not_passwords() {
        assert!(RoomPassword::new("").is_none());
        assert!(RoomPassword::new("   ").is_none());
        assert!(RoomPassword::new("cauldronburn").is_some());
    }

    #[test]
    fn hash_round_trips_and_rejects_other_passwords() {
        let password = RoomPassword::new("cauldronburn").expect("password");
        let hash = RoomSecretHash::hash(&password).expect("hash");
        assert!(hash.verify(&password));
        assert!(!hash.verify(&RoomPassword::new("cauldronburn ").expect("other")));
        assert!(!hash.as_stored().contains("cauldronburn"));
        let restored = RoomSecretHash::from_stored(hash.as_stored()).expect("phc");
        assert!(restored.verify(&password));
        assert!(RoomSecretHash::from_stored("not a phc string").is_none());
    }

    #[test]
    fn debug_output_never_shows_the_secret() {
        let password = RoomPassword::new("cauldronburn").expect("password");
        let hash = RoomSecretHash::hash(&password).expect("hash");
        assert!(!format!("{password:?}").contains("cauldronburn"));
        assert!(!format!("{hash:?}").contains(hash.as_stored()));
    }
}
