use kameo::actor::ActorRef;
use kameo::error::SendError;
use tracing::{debug, info, warn};

use crate::db::actor::{DbActor, DbQuery};
use crate::db::{row_value, ValueExt};
use crate::permissions::{
    AuthzIdError, AuthzUserJid, CheckPermission, DeleteTuple, ForTenant, ListSubjects, Object,
    ObjectType, Permission, PermissionActor, PermissionError, Relation, Subject, SubjectType,
    Tuple, WriteTuple,
};
use crate::server::tenant_admins::TenantAdmins;
use waddle_broker_core::identity::TenantId;

pub const DEPLOYMENT_SERVER_ID: &str = "deployment";

/// How a deployment's authorization store is seeded: the deployment object
/// and the tenant's resolved administrators, who hold its `owner` relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapMembershipConfig {
    pub server_id: String,
    admins: TenantAdmins,
}

impl BootstrapMembershipConfig {
    /// The deployment membership of a tenant whose administrators are
    /// `admins`: each is provisioned as the deployment's owner, every other
    /// account as a member.
    pub fn for_admins(admins: TenantAdmins) -> Self {
        Self {
            server_id: DEPLOYMENT_SERVER_ID.to_string(),
            admins,
        }
    }

    #[cfg(test)]
    pub fn new(admins: TenantAdmins) -> Self {
        Self::for_admins(admins)
    }

    /// The administrators this configuration provisions as owners.
    pub fn admins(&self) -> &TenantAdmins {
        &self.admins
    }

    /// The domain of the accounts this configuration is for.
    fn account_domain(&self) -> &str {
        self.admins.domain().as_str()
    }

    /// Whether `user_jid` is exactly the bare JID of a configured
    /// administrator. The comparison is the canonical text's equality: an
    /// account whose name differs from an administrator's only in case, or
    /// that is at another domain, is not one.
    fn owner_subject(&self, user_jid: &str) -> bool {
        AuthzUserJid::parse_exact(user_jid)
            .ok()
            .is_some_and(|jid| self.admins.admits(jid.jid()))
    }
}

pub async fn provision_user_membership_for_tenant(
    permission_actor: &ActorRef<PermissionActor>,
    tenant_id: Option<&TenantId>,
    config: &BootstrapMembershipConfig,
    user_jid: &str,
) -> Result<(), String> {
    let subject = Subject::user(user_jid);
    if config.owner_subject(user_jid) {
        let object = Object::new(ObjectType::Server, config.server_id.as_str());
        let tuple = Tuple::new(object, Relation::new("owner"), subject);
        write_tuple_if_absent_for_tenant(permission_actor, tenant_id, tuple).await?;

        debug!(
            user_jid = %user_jid,
            relation = "owner",
            "Provisioned deployment owner membership"
        );
        return Ok(());
    }

    let object = Object::new(ObjectType::Server, config.server_id.as_str());
    let tuple = Tuple::new(object, Relation::new("member"), subject);
    write_tuple_if_absent_for_tenant(permission_actor, tenant_id, tuple).await?;

    debug!(
        user_jid = %user_jid,
        relation = "member",
        "Provisioned bootstrap membership"
    );
    Ok(())
}

pub async fn provision_user_membership(
    permission_actor: &ActorRef<PermissionActor>,
    config: &BootstrapMembershipConfig,
    user_jid: &str,
) -> Result<(), String> {
    provision_user_membership_for_tenant(permission_actor, None, config, user_jid).await
}

pub async fn reconcile_user_membership_for_tenant(
    permission_actor: &ActorRef<PermissionActor>,
    tenant_id: &TenantId,
    config: &BootstrapMembershipConfig,
    user_jid: &str,
) -> Result<(), String> {
    if config.owner_subject(user_jid) {
        return provision_user_membership_for_tenant(
            permission_actor,
            Some(tenant_id),
            config,
            user_jid,
        )
        .await;
    }

    let subject = Subject::user(user_jid);
    let object = Object::new(ObjectType::Server, config.server_id.as_str());
    for permission in [Permission::Owner, Permission::Admin, Permission::Member] {
        let response = permission_actor
            .ask(ForTenant::new(
                tenant_id.clone(),
                CheckPermission {
                    subject: subject.clone(),
                    permission,
                    object: object.clone(),
                },
            ))
            .await
            .map_err(|err| format!("failed checking membership: {err}"))?;
        if response.allowed {
            return Ok(());
        }
    }

    provision_user_membership_for_tenant(permission_actor, Some(tenant_id), config, user_jid).await
}

pub async fn reconcile_user_membership(
    permission_actor: &ActorRef<PermissionActor>,
    config: &BootstrapMembershipConfig,
    user_jid: &str,
) -> Result<(), String> {
    if config.owner_subject(user_jid) {
        return provision_user_membership(permission_actor, config, user_jid).await;
    }

    let subject = Subject::user(user_jid);
    let object = Object::new(ObjectType::Server, config.server_id.as_str());
    for permission in [Permission::Owner, Permission::Admin, Permission::Member] {
        let response = permission_actor
            .ask(CheckPermission {
                subject: subject.clone(),
                permission,
                object: object.clone(),
            })
            .await
            .map_err(|err| format!("failed checking membership: {err}"))?;
        if response.allowed {
            return Ok(());
        }
    }

    provision_user_membership(permission_actor, config, user_jid).await
}

fn map_write_tuple_result<M>(
    result: Result<(), SendError<M, PermissionError>>,
) -> Result<(), String> {
    match result {
        Ok(()) => Ok(()),
        Err(SendError::ActorNotRunning(_)) => {
            Err("permission actor is not running while writing membership tuple".to_string())
        }
        Err(SendError::HandlerError(PermissionError::TupleAlreadyExists)) => Ok(()),
        Err(SendError::HandlerError(err)) => Err(format!("failed writing membership tuple: {err}")),
        Err(SendError::Timeout(_)) => {
            Err("timed out writing membership tuple through permission actor".to_string())
        }
        Err(err) => Err(format!(
            "permission actor failed writing membership tuple: {err}"
        )),
    }
}

async fn write_tuple_if_absent_for_tenant(
    permission_actor: &ActorRef<PermissionActor>,
    tenant_id: Option<&TenantId>,
    tuple: Tuple,
) -> Result<(), String> {
    match tenant_id {
        Some(tenant_id) => map_write_tuple_result(
            permission_actor
                .ask(ForTenant::new(tenant_id.clone(), WriteTuple { tuple }))
                .await,
        ),
        None => map_write_tuple_result(permission_actor.ask(WriteTuple { tuple }).await),
    }
}

pub async fn reconcile_existing_accounts(
    db_actor: &ActorRef<DbActor>,
    permission_actor: &ActorRef<PermissionActor>,
    config: &BootstrapMembershipConfig,
) -> Result<(), String> {
    let users = db_actor
        .ask(DbQuery {
            sql: "SELECT jid FROM users".to_string(),
            params: vec![],
        })
        .await
        .map_err(|err| format!("failed listing users for membership bootstrap: {err}"))?;

    let mut skipped = 0_u64;
    for row in users {
        let user_jid = row_value(&row, 0)
            .and_then(ValueExt::as_string)
            .map_err(|err| format!("failed decoding user jid: {err}"))?;
        let subject = match AuthzUserJid::parse_exact(&user_jid) {
            Ok(subject) => subject,
            Err(error) => {
                skipped += 1;
                warn_unrepresentable_account("users", error);
                continue;
            }
        };
        reconcile_user_membership(permission_actor, config, subject.jid().as_str()).await?;
    }

    let native_users = db_actor
        .ask(DbQuery {
            sql: "SELECT username, domain FROM native_users".to_string(),
            params: vec![],
        })
        .await
        .map_err(|err| format!("failed listing native users for membership bootstrap: {err}"))?;

    for row in native_users {
        let username = row_value(&row, 0)
            .and_then(ValueExt::as_string)
            .map_err(|err| format!("failed decoding native username: {err}"))?;
        let domain = row_value(&row, 1)
            .and_then(ValueExt::as_string)
            .map_err(|err| format!("failed decoding native domain: {err}"))?;
        let subject = match AuthzUserJid::from_account_parts(&username, &domain) {
            Ok(subject) => subject,
            Err(error) => {
                skipped += 1;
                warn_unrepresentable_account("native_users", error);
                continue;
            }
        };
        reconcile_user_membership(permission_actor, config, subject.jid().as_str()).await?;
    }

    info!(
        skipped_accounts = skipped,
        "Reconciled bootstrap memberships for existing accounts"
    );
    Ok(())
}

/// The existing accounts at the account domain `account_domain`: its rows of
/// `users` and of `native_users`, with the number of rows skipped because
/// they name no representable account.
pub(crate) async fn tenant_accounts(
    db_actor: &ActorRef<DbActor>,
    account_domain: &str,
) -> Result<(Vec<AuthzUserJid>, u64), String> {
    let users = db_actor
        .ask(DbQuery {
            sql: "SELECT jid FROM users".to_string(),
            params: vec![],
        })
        .await
        .map_err(|err| format!("failed listing users for membership bootstrap: {err}"))?;
    let mut accounts = Vec::new();
    let mut skipped = 0_u64;
    for row in users {
        let user_jid = row_value(&row, 0)
            .and_then(ValueExt::as_string)
            .map_err(|err| format!("failed decoding user jid: {err}"))?;
        match AuthzUserJid::parse_exact(&user_jid) {
            Ok(subject) => accounts.push(subject),
            Err(error) => {
                skipped += 1;
                warn_unrepresentable_account("users", error);
            }
        }
    }
    let native_users = db_actor
        .ask(DbQuery {
            sql: "SELECT username, domain FROM native_users WHERE domain = ?".to_string(),
            params: vec![account_domain.into()],
        })
        .await
        .map_err(|err| format!("failed listing native users for membership bootstrap: {err}"))?;
    for row in native_users {
        let username = row_value(&row, 0)
            .and_then(ValueExt::as_string)
            .map_err(|err| format!("failed decoding native username: {err}"))?;
        let domain = row_value(&row, 1)
            .and_then(ValueExt::as_string)
            .map_err(|err| format!("failed decoding native domain: {err}"))?;
        match AuthzUserJid::from_account_parts(&username, &domain) {
            Ok(subject) => accounts.push(subject),
            Err(error) => {
                skipped += 1;
                warn_unrepresentable_account("native_users", error);
            }
        }
    }
    accounts.retain(|subject| subject.jid().domain().as_str() == account_domain);
    Ok((accounts, skipped))
}

/// Reconcile, in the authorization store of the tenant `tenant_id`, the
/// deployment roles of every existing account at the account domain
/// `config` serves: a configured owner is provisioned as owner, any other
/// account keeps a role it holds or is provisioned as member. Accounts of
/// other domains belong to other tenants and are left alone.
pub async fn reconcile_tenant_accounts(
    db_actor: &ActorRef<DbActor>,
    permission_actor: &ActorRef<PermissionActor>,
    tenant_id: &TenantId,
    config: &BootstrapMembershipConfig,
) -> Result<(), String> {
    let account_domain = config.account_domain();
    let (accounts, skipped) = tenant_accounts(db_actor, account_domain).await?;
    for subject in &accounts {
        reconcile_user_membership_for_tenant(
            permission_actor,
            tenant_id,
            config,
            subject.jid().as_str(),
        )
        .await?;
    }

    info!(
        tenant_id = %tenant_id,
        skipped_accounts = skipped,
        "Reconciled bootstrap memberships for a tenant's existing accounts"
    );
    Ok(())
}

/// Write the deployment `owner` tuple of every administrator `config` names
/// into the authorization store of the tenant `tenant_id`, whether or not the
/// administrator's account exists yet. Idempotent.
pub async fn provision_admin_owners(
    permission_actor: &ActorRef<PermissionActor>,
    tenant_id: &TenantId,
    config: &BootstrapMembershipConfig,
) -> Result<(), String> {
    for admin in config.admins().jids() {
        provision_user_membership_for_tenant(
            permission_actor,
            Some(tenant_id),
            config,
            admin.as_str(),
        )
        .await?;
    }
    Ok(())
}

/// Delete, from the authorization store of the tenant `tenant_id`, the
/// deployment `owner` tuple of every user subject that is not one of the
/// administrators `config` names, and return the accounts whose tuple was
/// deleted. The configured administrators are the tenant's only owners: an
/// administrator removed from the manifest loses the relation here.
pub async fn revoke_removed_admin_owners(
    permission_actor: &ActorRef<PermissionActor>,
    tenant_id: &TenantId,
    config: &BootstrapMembershipConfig,
) -> Result<Vec<jid::BareJid>, String> {
    let object = Object::new(ObjectType::Server, config.server_id.as_str());
    let owner = Relation::new("owner");
    let subjects = permission_actor
        .ask(ForTenant::new(
            tenant_id.clone(),
            ListSubjects {
                object: object.clone(),
                relation: owner.clone(),
            },
        ))
        .await
        .map_err(|err| format!("failed listing deployment owners: {err}"))?;
    let mut removed = Vec::new();
    for subject in subjects {
        if subject.subject_type != SubjectType::User || config.owner_subject(&subject.id) {
            continue;
        }
        permission_actor
            .ask(ForTenant::new(
                tenant_id.clone(),
                DeleteTuple {
                    tuple: Tuple::new(object.clone(), owner.clone(), subject.clone()),
                },
            ))
            .await
            .map_err(|err| format!("failed revoking deployment ownership: {err}"))?;
        if let Ok(jid) = subject.id.parse::<jid::BareJid>() {
            removed.push(jid);
        }
    }
    Ok(removed)
}

/// An account whose address cannot be an authorization subject (for example
/// a stored username that the JID parser would rewrite) gets no bootstrap
/// membership. It is skipped so that the remaining accounts are still
/// reconciled; the log names the table and the reason, not the account.
fn warn_unrepresentable_account(table: &'static str, error: AuthzIdError) {
    warn!(
        table,
        reason = %error,
        "Skipping bootstrap membership for an account whose address is not a valid authorization subject"
    );
}

pub async fn reconcile_existing_accounts_or_warn(
    db_actor: &ActorRef<DbActor>,
    permission_actor: &ActorRef<PermissionActor>,
    config: &BootstrapMembershipConfig,
) {
    if let Err(error) = reconcile_existing_accounts(db_actor, permission_actor, config).await {
        warn!(error = %error, "Failed to reconcile bootstrap memberships");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::permissions::{CheckPermission, Permission};
    use kameo::actor::Spawn;
    use std::str::FromStr;
    use std::sync::Arc;

    fn config_for(admins: &[&str]) -> BootstrapMembershipConfig {
        let domain = jid::DomainPart::from_str("example.com").expect("domain");
        BootstrapMembershipConfig::new(TenantAdmins::parse(&domain, admins).expect("admins"))
    }

    #[tokio::test]
    async fn provisions_server_owner_and_default_member_through_permission_actor() {
        let db = Arc::new(
            Database::in_memory("bootstrap-membership")
                .await
                .expect("database"),
        );
        let actor = PermissionActor::spawn(PermissionActor::new_for_tests(db));
        let config = config_for(&["rawkode@example.com"]);

        // Bootstrap provisions deployment ownership only for an
        // administrator's exact bare JID, so the subjects are account JIDs.
        provision_user_membership(&actor, &config, "rawkode@example.com")
            .await
            .expect("owner");
        provision_user_membership(&actor, &config, "alice@example.com")
            .await
            .expect("member");
        // The same localpart at another domain is not the administrator.
        provision_user_membership(&actor, &config, "rawkode@other.example")
            .await
            .expect("member");

        let owner = actor
            .ask(CheckPermission {
                subject: Subject::user("rawkode@example.com"),
                permission: Permission::Owner,
                object: Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
            })
            .await
            .expect("owner check");
        let member = actor
            .ask(CheckPermission {
                subject: Subject::user("alice@example.com"),
                permission: Permission::Member,
                object: Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
            })
            .await
            .expect("member check");
        let impostor = actor
            .ask(CheckPermission {
                subject: Subject::user("rawkode@other.example"),
                permission: Permission::Owner,
                object: Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
            })
            .await
            .expect("impostor check");
        assert!(owner.allowed);
        assert!(member.allowed);
        assert!(!impostor.allowed);
    }

    #[tokio::test]
    async fn reconciliation_does_not_demote_existing_non_owner_roles() {
        let db = Arc::new(
            Database::in_memory("bootstrap-membership-existing")
                .await
                .expect("database"),
        );
        let actor = PermissionActor::spawn(PermissionActor::new_for_tests(db));
        let config = config_for(&["rawkode@example.com"]);

        actor
            .ask(WriteTuple {
                tuple: Tuple::new(
                    Object::new(ObjectType::Space, "space"),
                    Relation::new("admin"),
                    Subject::user("user-admin"),
                ),
            })
            .await
            .expect("write admin");

        reconcile_user_membership(&actor, &config, "user-admin")
            .await
            .expect("reconcile");

        let admin = actor
            .ask(CheckPermission {
                subject: Subject::user("user-admin"),
                permission: Permission::Admin,
                object: Object::new(ObjectType::Space, "space"),
            })
            .await
            .expect("admin check");

        assert!(admin.allowed);
    }
}
