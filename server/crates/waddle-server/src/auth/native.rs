//! Native user authentication storage for XEP-0077 In-Band Registration.
//!
//! This module provides storage and verification for native XMPP users who
//! authenticate via SCRAM-SHA-256 rather than external OAuth/OIDC. Native users
//! can be registered via XEP-0077 In-Band Registration.
//!
//! ## Security Model
//!
//! - Passwords are hashed using Argon2id (memory-hard, recommended by OWASP)
//! - SCRAM keys (StoredKey, ServerKey) are derived and stored for authentication
//! - Plaintext passwords are never stored
//! - Each user has a unique random salt

use crate::db::Value;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use base64::prelude::{Engine, BASE64_STANDARD};
use kameo::actor::ActorRef;
use tracing::debug;
use waddle_xmpp::ScramCredentials;

use crate::db::actor::{DbActor, DbExecute, DbQuery, DbQueryOne};
use crate::db::{row_value, ValueExt};

use super::directory::{canonical_account_jid, exact_account_jid};
use super::retirement::JID_NOT_RETIRED_SQL;
use super::AuthError;
use waddle_xmpp::identity::{
    AccountLocalpart, CanonicalBareJid, CanonicalDomain, ACCOUNT_LOCALPART_MAX_BYTES,
};

/// Default PBKDF2 iteration count for SCRAM key derivation.
/// 4096 is the minimum recommended by RFC 7677.
pub const DEFAULT_SCRAM_ITERATIONS: u32 = 4096;

/// Request to register a new native user via XEP-0077.
#[derive(Debug, Clone)]
pub struct RegisterRequest {
    /// Desired username (local part of JID)
    pub username: String,
    /// Domain (typically the server domain)
    pub domain: String,
    /// Plaintext password (will be hashed)
    pub password: String,
    /// Optional email for recovery
    pub email: Option<String>,
}

/// Native user store for XEP-0077 registration and SCRAM authentication.
#[derive(Clone)]
pub struct NativeUserStore {
    /// Database actor
    actor: ActorRef<DbActor>,
}

impl NativeUserStore {
    /// Create a new native user store.
    pub fn new(actor: ActorRef<DbActor>) -> Self {
        Self { actor }
    }

    /// Register a new native user.
    ///
    /// This creates the user with:
    /// - Argon2id password hash
    /// - SCRAM-SHA-256 keys (StoredKey, ServerKey)
    /// - Random salt
    ///
    /// Returns the user ID on success.
    pub async fn register(&self, request: RegisterRequest) -> Result<i64, AuthError> {
        // A new account must be in the account profile; its canonical bare
        // JID is its lookup key.
        let jid = Self::validate_new_account(&request.username, &request.domain)?;

        // Check if the JID is already held, including by a name registered
        // before the account profile that folds to the same key.
        if self.user_exists(&request.username, &request.domain).await? {
            return Err(AuthError::UserAlreadyExists(request.username));
        }

        // Generate Argon2id hash
        let argon2 = Argon2::default();
        let salt = SaltString::generate(&mut OsRng);
        let password_hash = argon2
            .hash_password(request.password.as_bytes(), &salt)
            .map_err(|e| AuthError::CryptoError(format!("Failed to hash password: {}", e)))?
            .to_string();

        // Generate SCRAM salt and keys
        let scram_salt = generate_scram_salt();
        let scram_salt_b64 = BASE64_STANDARD.encode(&scram_salt);
        let (stored_key, server_key) = waddle_xmpp::auth::scram::generate_scram_keys(
            &request.password,
            &scram_salt,
            DEFAULT_SCRAM_ITERATIONS,
        );

        // Insert into database
        let email_str = request.email.as_deref();
        let rows = self
            .actor
            .ask(DbQuery {
                // The account is created only where the ledger of retired
                // JIDs does not hold its JID: the condition is part of the
                // statement that creates the row (`auth::retirement`). Its
                // tenant is its canonical domain.
                sql: format!(
                    "INSERT INTO native_users (username, domain, jid_key, tenant_id, password_hash, \
                     salt, iterations, stored_key, server_key, email) \
                     SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ? WHERE {JID_NOT_RETIRED_SQL} RETURNING id"
                ),
                params: vec![
                    request.username.as_str().into(),
                    request.domain.as_str().into(),
                    jid.as_str().into(),
                    jid.domain().as_str().into(),
                    password_hash.into(),
                    scram_salt_b64.into(),
                    i64::from(DEFAULT_SCRAM_ITERATIONS).into(),
                    stored_key.into(),
                    server_key.into(),
                    email_str.into(),
                    jid.as_str().into(),
                ],
            })
            .await
            .map_err(db_err)?;

        // No row: the JID is retired, and is never issued again.
        let user_id: i64 = rows
            .into_iter()
            .next()
            .ok_or(AuthError::JidRetired)?
            .first()
            .cloned()
            .ok_or_else(|| AuthError::DatabaseError("insert did not return id".to_string()))
            .and_then(|value| match value {
                crate::db::Value::Integer(v) => Ok(v),
                other => Err(AuthError::DatabaseError(format!(
                    "insert returned unexpected id type: {:?}",
                    other
                ))),
            })?;

        debug!(
            username = %request.username,
            domain = %request.domain,
            user_id = user_id,
            "Native user registered"
        );

        Ok(user_id)
    }

    /// The canonical bare JID a new account `username@domain` would hold,
    /// or why it cannot be provisioned: the username must be in the account
    /// profile ([`AccountLocalpart`]) and the domain already canonical, each
    /// exactly as given. Callers that act on an account by name before
    /// registering it validate first, because lookups by a name outside the
    /// profile fold it onto another account's key.
    pub fn validate_new_account(
        username: &str,
        domain: &str,
    ) -> Result<CanonicalBareJid, AuthError> {
        let localpart = validate_username(username)?;
        let domain = CanonicalDomain::parse_canonical(domain).map_err(|_| {
            AuthError::InvalidRequest("account domain is not in canonical form".to_string())
        })?;
        Ok(localpart.account_jid(&domain))
    }

    /// Check if an account holds the JID `username@domain`, in whatever case
    /// or Unicode form it was registered. A row a node predating the lookup
    /// keys wrote counts before the backfill keys it, so registering a
    /// case variant of its name cannot take its JID meanwhile.
    pub async fn user_exists(&self, username: &str, domain: &str) -> Result<bool, AuthError> {
        let Some(jid) = canonical_account_jid(username, domain) else {
            return Ok(false);
        };
        let row = self
            .actor
            .ask(DbQueryOne {
                sql: "SELECT 1 FROM native_users WHERE jid_key = ?".to_string(),
                params: vec![jid.as_str().into()],
            })
            .await
            .map_err(db_err)?;

        Ok(row.is_some() || !self.unkeyed_ids(&jid).await?.is_empty())
    }

    /// Get SCRAM credentials for the account holding exactly
    /// `username@domain`. A username that preparation would change (`ALICE`
    /// for `alice`) names no account, so it never authenticates as the
    /// account its folded form keys.
    pub async fn get_scram_credentials(
        &self,
        username: &str,
        domain: &str,
    ) -> Result<Option<ScramCredentials>, AuthError> {
        let Some(jid) = exact_account_jid(username, domain) else {
            return Ok(None);
        };
        let row = self
            .actor
            .ask(DbQueryOne {
                sql: r#"
                    SELECT salt, iterations, stored_key, server_key
                    FROM native_users
                    WHERE jid_key = ?
                "#
                .to_string(),
                params: vec![jid.as_str().into()],
            })
            .await
            .map_err(db_err)?;

        match row {
            Some(row) => {
                let iterations = match row_value(&row, 1).map_err(db_err)? {
                    crate::db::Value::Integer(value) => *value,
                    other => {
                        return Err(AuthError::DatabaseError(format!(
                            "invalid iterations value: {:?}",
                            other
                        )));
                    }
                };
                let salt_b64 = row_value(&row, 0)
                    .and_then(ValueExt::as_string)
                    .map_err(db_err)?;
                let stored_key = match row_value(&row, 2).map_err(db_err)? {
                    crate::db::Value::Blob(value) => value.clone(),
                    other => {
                        return Err(AuthError::DatabaseError(format!(
                            "invalid stored_key value: {:?}",
                            other
                        )));
                    }
                };
                let server_key = match row_value(&row, 3).map_err(db_err)? {
                    crate::db::Value::Blob(value) => value.clone(),
                    other => {
                        return Err(AuthError::DatabaseError(format!(
                            "invalid server_key value: {:?}",
                            other
                        )));
                    }
                };
                Ok(Some(ScramCredentials {
                    salt_b64,
                    iterations: iterations as u32,
                    stored_key,
                    server_key,
                }))
            }
            None => Ok(None),
        }
    }

    /// Verify a password for a native user using Argon2id.
    #[cfg(test)]
    pub async fn verify_password(
        &self,
        username: &str,
        domain: &str,
        password: &str,
    ) -> Result<bool, AuthError> {
        use argon2::password_hash::PasswordVerifier;

        let Some(jid) = canonical_account_jid(username, domain) else {
            return Ok(false);
        };
        let row = self
            .actor
            .ask(DbQueryOne {
                sql: "SELECT password_hash FROM native_users WHERE jid_key = ?".to_string(),
                params: vec![jid.as_str().into()],
            })
            .await
            .map_err(db_err)?;

        match row {
            Some(row) => {
                let hash_str = row_value(&row, 0)
                    .and_then(ValueExt::as_string)
                    .map_err(db_err)?;
                let parsed_hash = argon2::password_hash::PasswordHash::new(&hash_str)
                    .map_err(|e| AuthError::CryptoError(format!("Invalid password hash: {}", e)))?;
                Ok(Argon2::default()
                    .verify_password(password.as_bytes(), &parsed_hash)
                    .is_ok())
            }
            None => Ok(false),
        }
    }

    /// Update a user's password.
    ///
    /// This regenerates both the Argon2id hash and SCRAM keys.
    #[cfg(test)]
    pub async fn update_password(
        &self,
        username: &str,
        domain: &str,
        new_password: &str,
    ) -> Result<(), AuthError> {
        // Generate new Argon2id hash
        let argon2 = Argon2::default();
        let salt = SaltString::generate(&mut OsRng);
        let password_hash = argon2
            .hash_password(new_password.as_bytes(), &salt)
            .map_err(|e| AuthError::CryptoError(format!("Failed to hash password: {}", e)))?
            .to_string();

        // Generate new SCRAM salt and keys
        let scram_salt = generate_scram_salt();
        let scram_salt_b64 = BASE64_STANDARD.encode(&scram_salt);
        let (stored_key, server_key) = waddle_xmpp::auth::scram::generate_scram_keys(
            new_password,
            &scram_salt,
            DEFAULT_SCRAM_ITERATIONS,
        );

        let affected = self
            .actor
            .ask(DbExecute {
                sql: r#"
                    UPDATE native_users
                    SET password_hash = ?, salt = ?, stored_key = ?, server_key = ?, updated_at = datetime('now')
                    WHERE jid_key = ?
                "#
                .to_string(),
                params: vec![
                    password_hash.into(),
                    scram_salt_b64.into(),
                    stored_key.into(),
                    server_key.into(),
                    canonical_account_jid(username, domain)
                        .as_ref()
                        .map(|jid| jid.as_str())
                        .into(),
                ],
            })
            .await
            .map_err(|e| AuthError::DatabaseError(format!("Failed to update password: {}", e)))?;

        if affected == 0 {
            return Err(AuthError::UserNotFound(format!("{}@{}", username, domain)));
        }

        debug!(username = %username, domain = %domain, "Password updated for native user");
        Ok(())
    }

    /// Delete the native account holding the JID `username@domain`, and any
    /// row naming that JID that was written without its lookup key.
    pub async fn delete_user(&self, username: &str, domain: &str) -> Result<bool, AuthError> {
        let Some(jid) = canonical_account_jid(username, domain) else {
            return Ok(false);
        };
        let mut affected = 0;
        for id in self.unkeyed_ids(&jid).await? {
            affected += self
                .delete_rows("DELETE FROM native_users WHERE id = ?", id)
                .await?;
        }
        affected += self
            .delete_rows("DELETE FROM native_users WHERE jid_key = ?", jid.as_str())
            .await?;

        if affected > 0 {
            debug!(username = %username, domain = %domain, "Native user deleted");
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Rows naming `jid` that were written without a lookup key: before the
    /// keys existed, or by a node predating them during a rolling upgrade,
    /// until the periodic backfill keys them. Usually none, so the names are
    /// compared in Rust, the only place their canonical form is computed.
    async fn unkeyed_ids(&self, jid: &jid::BareJid) -> Result<Vec<i64>, AuthError> {
        let rows = self
            .actor
            .ask(DbQuery {
                sql: "SELECT id, username, domain FROM native_users WHERE jid_key IS NULL"
                    .to_string(),
                params: vec![],
            })
            .await
            .map_err(db_err)?;
        let mut ids = Vec::new();
        for row in rows {
            let crate::db::Value::Integer(id) = *row_value(&row, 0).map_err(db_err)? else {
                return Err(AuthError::DatabaseError(
                    "invalid native user id".to_string(),
                ));
            };
            let username = row_value(&row, 1)
                .and_then(ValueExt::as_string)
                .map_err(db_err)?;
            let domain = row_value(&row, 2)
                .and_then(ValueExt::as_string)
                .map_err(db_err)?;
            if canonical_account_jid(&username, &domain).as_ref() == Some(jid) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    async fn delete_rows(&self, sql: &str, param: impl Into<Value>) -> Result<u64, AuthError> {
        self.actor
            .ask(DbExecute {
                sql: sql.to_string(),
                params: vec![param.into()],
            })
            .await
            .map_err(|e| AuthError::DatabaseError(format!("Failed to delete user: {}", e)))
    }
}

/// Generate a random SCRAM salt (16 bytes).
fn generate_scram_salt() -> Vec<u8> {
    rand::random::<[u8; 16]>().to_vec()
}

/// Helper to convert database errors to AuthError.
fn db_err<E: std::fmt::Display>(e: E) -> AuthError {
    AuthError::DatabaseError(e.to_string())
}

/// Validate a username for a new account: it must be in the account profile
/// ([`AccountLocalpart`]) exactly as given. Nothing is lowercased or removed,
/// so the account's name, its bound JID and its lookup key are one spelling.
fn validate_username(username: &str) -> Result<AccountLocalpart, AuthError> {
    AccountLocalpart::parse(username).map_err(|_| {
        AuthError::InvalidUsername(format!(
            "Username must be 1 to {ACCOUNT_LOCALPART_MAX_BYTES} lowercase ASCII letters, digits, '.', '_', '-' or '+'"
        ))
    })
}

#[cfg(test)]
mod tests;
