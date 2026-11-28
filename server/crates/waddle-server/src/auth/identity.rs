use crate::auth::directory::canonical_localpart;
use crate::auth::retirement::{retirement_key, JID_NOT_RETIRED_SQL};
use crate::auth::{localpart_to_jid, username_to_localpart, AuthError, AuthProviderConfig};
use kameo::actor::ActorRef;
use waddle_xmpp::identity::AccountLocalpart;

/// The provider part of a fallback account name such as `ext_github_…`.
const PROVIDER_COMPONENT_MAX_BYTES: usize = 32;

use crate::db::actor::{DbActor, DbExecute, DbQuery};
use crate::db::{row_value, ValueExt};
use chrono::Utc;
use jid::BareJid;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::str::FromStr;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentityClaims {
    pub subject: String,
    pub issuer: Option<String>,
    pub preferred_username: Option<String>,
    pub name: Option<String>,
    pub email: Option<String>,
    pub email_verified: Option<bool>,
    pub avatar_url: Option<String>,
    pub raw_claims: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRecord {
    /// Bare JID principal (e.g. `alice@example.com`). Immutable once created.
    pub jid: String,
    pub username: String,
    pub xmpp_localpart: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub primary_email: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkedIdentity {
    pub issuer: String,
    pub subject: String,
    pub user: UserRecord,
}

pub struct IdentityService {
    actor: ActorRef<DbActor>,
}

impl IdentityService {
    pub fn new(actor: ActorRef<DbActor>) -> Self {
        Self { actor }
    }

    pub async fn resolve_or_create_user(
        &self,
        provider: &AuthProviderConfig,
        claims: &IdentityClaims,
        domain: &str,
    ) -> Result<LinkedIdentity, AuthError> {
        let subject = claims.subject.trim();
        if subject.is_empty() {
            return Err(AuthError::InvalidRequest(
                "missing provider subject claim".to_string(),
            ));
        }

        let issuer = Self::identity_issuer(provider, claims)?;

        if let Some(existing) = self
            .find_by_issuer_subject(&issuer, subject, domain)
            .await?
        {
            // The bare JID is immutable: reconciliation only refreshes
            // mutable profile fields, never the localpart/JID/username.
            let user = self.reconcile_existing_user(claims, &existing).await?;
            self.update_identity_last_login(provider, claims, &issuer, subject, &user.jid)
                .await?;
            return Ok(LinkedIdentity {
                issuer,
                subject: subject.to_string(),
                user,
            });
        }

        let user = match self.create_user(provider, claims, &issuer, domain).await {
            Ok(user) => user,
            Err(AuthError::UserAlreadyExists(username)) => {
                // A concurrent first sign-in of this same identity may have
                // created the account between the lookup above and the
                // insert: that is this identity's account, not a clash.
                if let Some(existing) = self
                    .find_by_issuer_subject(&issuer, subject, domain)
                    .await?
                {
                    let user = self.reconcile_existing_user(claims, &existing).await?;
                    self.update_identity_last_login(provider, claims, &issuer, subject, &user.jid)
                        .await?;
                    return Ok(LinkedIdentity {
                        issuer,
                        subject: subject.to_string(),
                        user,
                    });
                }
                return Err(AuthError::UserAlreadyExists(username));
            }
            Err(error) => return Err(error),
        };
        self.insert_identity(provider, claims, &issuer, &user.jid, domain)
            .await?;

        Ok(LinkedIdentity {
            issuer,
            subject: subject.to_string(),
            user,
        })
    }

    fn identity_issuer(
        provider: &AuthProviderConfig,
        claims: &IdentityClaims,
    ) -> Result<String, AuthError> {
        claims
            .issuer
            .as_deref()
            .or(provider.issuer.as_deref())
            .map(Self::normalize_issuer)
            .filter(|issuer| !issuer.is_empty())
            .ok_or_else(|| {
                AuthError::InvalidRequest(
                    "missing issuer for identity mapping (issuer+sub required)".to_string(),
                )
            })
    }

    fn normalize_issuer(issuer: &str) -> String {
        issuer.trim().trim_end_matches('/').to_string()
    }

    async fn find_by_issuer_subject(
        &self,
        issuer: &str,
        subject: &str,
        domain: &str,
    ) -> Result<Option<UserRecord>, AuthError> {
        let query = r#"
            SELECT u.jid, u.username, u.xmpp_localpart, u.display_name, u.avatar_url, u.primary_email
            FROM auth_identities ai
            JOIN users u ON u.jid = ai.user_jid
            WHERE ai.issuer = ? AND ai.subject = ?
        "#;

        let rows = self
            .actor
            .ask(DbQuery {
                sql: query.to_string(),
                params: vec![issuer.into(), subject.into()],
            })
            .await
            .map_err(|e| AuthError::DatabaseError(format!("Failed to query identity: {}", e)))?;

        for row in rows {
            let jid = row_value(&row, 0)
                .and_then(ValueExt::as_string)
                .map_err(|e| AuthError::DatabaseError(format!("Failed to get user jid: {}", e)))?;
            let matches_domain = BareJid::from_str(&jid)
                .is_ok_and(|parsed| parsed.domain().as_str().eq_ignore_ascii_case(domain));
            if !matches_domain {
                continue;
            }
            return Ok(Some(UserRecord {
                jid,
                username: row_value(&row, 1)
                    .and_then(ValueExt::as_string)
                    .map_err(|e| {
                        AuthError::DatabaseError(format!("Failed to get username: {}", e))
                    })?,
                xmpp_localpart: row_value(&row, 2)
                    .and_then(ValueExt::as_string)
                    .map_err(|e| {
                        AuthError::DatabaseError(format!("Failed to get xmpp_localpart: {}", e))
                    })?,
                display_name: row_value(&row, 3)
                    .and_then(ValueExt::as_optional_string)
                    .map_err(|e| {
                        AuthError::DatabaseError(format!("Failed to get display_name: {}", e))
                    })?,
                avatar_url: row_value(&row, 4)
                    .and_then(ValueExt::as_optional_string)
                    .map_err(|e| {
                        AuthError::DatabaseError(format!("Failed to get avatar_url: {}", e))
                    })?,
                primary_email: row_value(&row, 5)
                    .and_then(ValueExt::as_optional_string)
                    .map_err(|e| {
                        AuthError::DatabaseError(format!("Failed to get primary_email: {}", e))
                    })?,
            }));
        }
        Ok(None)
    }

    fn derive_base_username(
        provider: &AuthProviderConfig,
        claims: &IdentityClaims,
        issuer: &str,
    ) -> String {
        // Each source is used only when its slug keeps at least one
        // character; a name with nothing to transliterate falls through to
        // the next source and finally to the subject digest.
        if let Some(slug) = claims
            .preferred_username
            .as_deref()
            .and_then(username_to_localpart)
        {
            return slug;
        }

        if let Some(claim_key) = provider.username_claim.as_deref() {
            if let Some(slug) = claims
                .raw_claims
                .get(claim_key)
                .and_then(|v| v.as_str())
                .and_then(username_to_localpart)
            {
                return slug;
            }
        }

        if let Some(slug) = claims
            .email
            .as_deref()
            .and_then(|email| email.split_once('@'))
            .and_then(|(local, _)| username_to_localpart(local))
        {
            return slug;
        }

        // Keep the fallback within the account profile's length with its
        // digest intact: `ext_` + provider + `_` + 12 hex digits.
        let mut provider_component =
            username_to_localpart(&provider.id).unwrap_or_else(|| "provider".to_string());
        provider_component.truncate(PROVIDER_COMPONENT_MAX_BYTES);

        let digest = Sha256::digest(format!("{}:{}", issuer, claims.subject.trim()).as_bytes());
        let short = hex::encode(&digest[..6]);
        format!("ext_{}_{}", provider_component, short)
    }

    async fn create_user(
        &self,
        provider: &AuthProviderConfig,
        claims: &IdentityClaims,
        issuer: &str,
        domain: &str,
    ) -> Result<UserRecord, AuthError> {
        // The account is named by the identity provider: the name comes from
        // the provider's claims and is never invented. When that name is
        // already held by another identity, or belonged to a retired account,
        // sign-in fails rather than issuing a variant such as `alice1`: a
        // numbered name would be a second account for the same person (two
        // providers asserting one username) or an impersonation of someone
        // else's name.
        let username = Self::derive_base_username(provider, claims, issuer);

        // New accounts are named in the account profile exactly; the
        // localpart, its key and the bare JID are one spelling.
        let xmpp_localpart = AccountLocalpart::parse(&username)
            .map_err(|error| {
                AuthError::InvalidUsername(format!(
                    "derived account name is outside the account profile: {error}"
                ))
            })?
            .to_string();
        // The bare JID is the immutable principal and primary key.
        let jid = localpart_to_jid(&xmpp_localpart, domain)?;
        let now = Utc::now().to_rfc3339();

        // A name whose JID belonged to a retired account is not free: the
        // account is created only where the ledger of retired JIDs does not
        // hold the JID, in the statement that creates the row
        // (`auth::retirement`). A JID without a canonical form is not a name
        // an account can take either.
        let Some(retirement_key) = retirement_key(&xmpp_localpart, domain) else {
            return Err(AuthError::InvalidUsername(format!(
                "account name {username:?} has no canonical form"
            )));
        };
        let insert = format!(
            "INSERT INTO users (jid, username, xmpp_localpart, localpart_key, display_name, \
             avatar_url, primary_email, created_at, updated_at, tenant_id) \
             SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ? WHERE {JID_NOT_RETIRED_SQL}"
        );

        let result = self
            .actor
            .ask(DbExecute {
                sql: insert,
                params: vec![
                    jid.clone().into(),
                    username.clone().into(),
                    xmpp_localpart.clone().into(),
                    canonical_localpart(&xmpp_localpart)
                        .as_ref()
                        .map(|key| key.as_str())
                        .into(),
                    claims.name.clone().into(),
                    claims.avatar_url.clone().into(),
                    claims.email.clone().into(),
                    now.clone().into(),
                    now.clone().into(),
                    domain.into(),
                    retirement_key.into(),
                ],
            })
            .await;

        match result {
            // Nothing was inserted: the JID is retired and is never issued
            // to a new holder.
            Ok(0) => Err(AuthError::JidRetired),
            Ok(_) => Ok(UserRecord {
                jid,
                username,
                xmpp_localpart,
                display_name: claims.name.clone(),
                avatar_url: claims.avatar_url.clone(),
                primary_email: claims.email.clone(),
            }),
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("UNIQUE") || msg.contains("constraint") {
                    // Another identity already holds this name in the tenant.
                    return Err(AuthError::UserAlreadyExists(username));
                }
                Err(AuthError::DatabaseError(format!(
                    "Failed to insert user: {}",
                    err
                )))
            }
        }
    }

    /// Refresh the mutable profile fields of an existing user from the
    /// latest identity claims.
    ///
    /// The bare JID is the immutable principal (primary key referenced by
    /// sessions, identities, messages, and permission tuples), so the
    /// localpart/JID/username are never rewritten here — only
    /// `display_name`, `avatar_url`, and `primary_email`.
    async fn reconcile_existing_user(
        &self,
        claims: &IdentityClaims,
        existing: &UserRecord,
    ) -> Result<UserRecord, AuthError> {
        let now = Utc::now().to_rfc3339();

        self.actor
            .ask(DbExecute {
                sql: r#"
                    UPDATE users
                    SET display_name = ?, avatar_url = ?, primary_email = ?, updated_at = ?
                    WHERE jid = ?
                "#
                .to_string(),
                params: vec![
                    claims.name.clone().into(),
                    claims.avatar_url.clone().into(),
                    claims.email.clone().into(),
                    now.into(),
                    existing.jid.clone().into(),
                ],
            })
            .await
            .map_err(|err| {
                AuthError::DatabaseError(format!(
                    "Failed to update user from identity claims: {}",
                    err
                ))
            })?;

        Ok(UserRecord {
            jid: existing.jid.clone(),
            username: existing.username.clone(),
            xmpp_localpart: existing.xmpp_localpart.clone(),
            display_name: claims.name.clone(),
            avatar_url: claims.avatar_url.clone(),
            primary_email: claims.email.clone(),
        })
    }

    async fn insert_identity(
        &self,
        provider: &AuthProviderConfig,
        claims: &IdentityClaims,
        issuer: &str,
        user_jid: &str,
        domain: &str,
    ) -> Result<(), AuthError> {
        let now = Utc::now().to_rfc3339();
        let identity_id = Uuid::new_v4().to_string();
        let raw = serde_json::to_string(&claims.raw_claims)
            .map_err(|e| AuthError::DatabaseError(format!("Failed to serialize claims: {}", e)))?;

        self.actor
            .ask(DbExecute {
                sql: r#"
                    INSERT INTO auth_identities (
                        id, user_jid, provider_id, issuer, subject, email, email_verified,
                        raw_claims_json, created_at, last_login_at, tenant_id
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                "#
                .to_string(),
                params: vec![
                    identity_id.into(),
                    user_jid.into(),
                    provider.id.clone().into(),
                    issuer.into(),
                    claims.subject.clone().into(),
                    claims.email.clone().into(),
                    // `email_verified` is INTEGER. Map through i64 so
                    // the typed-null path picks `NullInteger` for None
                    // (Postgres binds `Option::<i64>::None`); a bare
                    // `Option<bool>::into()` would also produce
                    // `NullInteger`, but the explicit `i64::from` keeps
                    // the Some-arm wire shape obvious next to the email
                    // text bind above.
                    claims.email_verified.map(i64::from).into(),
                    raw.into(),
                    now.clone().into(),
                    now.into(),
                    domain.into(),
                ],
            })
            .await
            .map_err(|e| AuthError::DatabaseError(format!("Failed to insert identity: {}", e)))?;

        Ok(())
    }

    async fn update_identity_last_login(
        &self,
        provider: &AuthProviderConfig,
        claims: &IdentityClaims,
        issuer: &str,
        subject: &str,
        user_jid: &str,
    ) -> Result<(), AuthError> {
        let now = Utc::now().to_rfc3339();
        let raw = serde_json::to_string(&claims.raw_claims)
            .map_err(|e| AuthError::DatabaseError(format!("Failed to serialize claims: {}", e)))?;

        self.actor
            .ask(DbExecute {
                sql: "UPDATE auth_identities
                      SET last_login_at = ?, provider_id = ?, email = ?, email_verified = ?, raw_claims_json = ?
                      WHERE issuer = ? AND subject = ? AND user_jid = ?"
                    .to_string(),
                params: vec![
                    now.into(),
                    provider.id.clone().into(),
                    claims.email.clone().into(),
                    // INTEGER column — see comment on the insert path above.
                    claims.email_verified.map(i64::from).into(),
                    raw.into(),
                    issuer.into(),
                    subject.into(),
                    user_jid.into(),
                ],
            })
            .await
            .map_err(|e| {
                AuthError::DatabaseError(format!("Failed to update identity login timestamp: {}", e))
            })?;

        Ok(())
    }
}

#[cfg(test)]
mod tests;
