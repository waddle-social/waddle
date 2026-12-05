use std::str::FromStr;

use jid::DomainPart;
use kameo::actor::ActorRef;
use tracing::{debug, warn};
use waddle_xmpp::XmppError;

use crate::auth::{AuthError, NativeUserStore, RegisterRequest};
use crate::permissions::{AuthzUserJid, PermissionActor};
use crate::server::bootstrap_membership::{provision_user_membership, BootstrapMembershipConfig};
use crate::server::tenant_admins::TenantAdmins;

pub(crate) async fn lookup_scram_credentials(
    native_user_store: &NativeUserStore,
    domain: &str,
    username: &str,
) -> Result<Option<waddle_xmpp::ScramCredentials>, XmppError> {
    debug!(
        username = username,
        domain = %domain,
        "Looking up SCRAM credentials for native user"
    );

    match native_user_store
        .get_scram_credentials(username, domain)
        .await
    {
        Ok(Some(creds)) => {
            debug!(username = username, "Found SCRAM credentials");
            Ok(Some(creds))
        }
        Ok(None) => {
            debug!(username = username, "No SCRAM credentials found");
            Ok(None)
        }
        Err(e) => {
            warn!(username = username, error = %e, "Failed to lookup SCRAM credentials");
            Err(XmppError::internal(format!("Database error: {}", e)))
        }
    }
}

pub(crate) async fn register_native_user(
    native_user_store: &NativeUserStore,
    permission_actor: &ActorRef<PermissionActor>,
    domain: &str,
    username: &str,
    password: &str,
    email: Option<&str>,
) -> Result<(), XmppError> {
    debug!(
        username = username,
        domain = %domain,
        has_email = email.is_some(),
        "Registering native user via XEP-0077"
    );

    // Every account becomes an authorization subject as soon as it exists.
    // Reject a username that cannot be one before creating the account, so a
    // failed membership grant never leaves a registered account behind.
    let subject = match AuthzUserJid::from_account_parts(username, domain) {
        Ok(subject) => subject,
        Err(error) => {
            warn!(reason = %error, "Registration failed: username is not a valid account address");
            return Err(XmppError::not_acceptable(Some(
                "Username is not a normalized JID localpart".to_string(),
            )));
        }
    };

    // In-band registration provisions members: a tenant's administrators are
    // its manifest's, provisioned when the tenant is, never by registering.
    let account_domain_admins = DomainPart::from_str(domain)
        .map(|domain| TenantAdmins::none(&domain))
        .map_err(|_| {
            XmppError::not_acceptable(Some("Registration domain is not valid".to_string()))
        })?;

    let request = RegisterRequest {
        username: username.to_string(),
        domain: domain.to_string(),
        password: password.to_string(),
        email: email.map(|s| s.to_string()),
    };

    match native_user_store.register(request).await {
        Ok(user_id) => {
            provision_user_membership(
                permission_actor,
                &BootstrapMembershipConfig::for_admins(account_domain_admins),
                subject.jid().as_str(),
            )
            .await
            .map_err(|err| {
                XmppError::internal(format!("Failed to provision account membership: {err}"))
            })?;
            debug!(
                username = username,
                user_id = user_id,
                "Native user registered successfully"
            );
            Ok(())
        }
        Err(AuthError::UserAlreadyExists(_)) => {
            warn!(
                username = username,
                "Registration failed: user already exists"
            );
            Err(XmppError::conflict(Some(format!(
                "User '{}' already exists",
                username
            ))))
        }
        Err(AuthError::InvalidUsername(msg)) => {
            warn!(username = username, error = %msg, "Registration failed: invalid username");
            Err(XmppError::not_acceptable(Some(msg)))
        }
        Err(e) => {
            warn!(username = username, error = %e, "Registration failed");
            Err(XmppError::internal(format!("Registration failed: {}", e)))
        }
    }
}

pub(crate) async fn native_user_exists(
    native_user_store: &NativeUserStore,
    domain: &str,
    username: &str,
) -> Result<bool, XmppError> {
    debug!(
        username = username,
        domain = %domain,
        "Checking if native user exists"
    );

    match native_user_store.user_exists(username, domain).await {
        Ok(exists) => Ok(exists),
        Err(e) => {
            warn!(username = username, error = %e, "Failed to check user existence");
            Err(XmppError::internal(format!("Database error: {}", e)))
        }
    }
}
