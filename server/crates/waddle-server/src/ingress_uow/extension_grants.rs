//! Durable plugin grants, synchronized only by explicit configuration lifecycle work.

use std::collections::HashSet;

use chrono::Utc;
use jid::{BareJid, DomainPart};
use uuid::Uuid;
use waddle_extensions::PluginId;
use waddle_xmpp::auth::{ExtensionGrantId, ExtensionGrantRef, ExtensionGrantScope};

use super::{IngressUowError, IngressUowTransaction};
use crate::db::{Row, WriteTransaction};

/// Complete send capability and provider-room configuration for one plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredPluginGrants {
    pub plugin: PluginId,
    pub can_send: bool,
    pub provider_rooms: Vec<BareJid>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GrantSync {
    pub inserted: u64,
    pub revoked: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantAssertion {
    Asserted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GrantAssertionFailure {
    #[error("extension grant does not exist")]
    Missing,
    #[error("extension grant was revoked")]
    Revoked,
    #[error("extension grant reference does not match durable authority")]
    Mismatch,
    #[error("extension requester no longer exists")]
    RequesterGone,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ExtensionGrantRepository;

impl ExtensionGrantRepository {
    /// Reconcile `tenant`'s complete configured plugin set. Grants of other
    /// tenants are left as they are. `tenant` is the tenant's XMPP account
    /// domain, the `tenant_id` of its rows.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn sync_configured(
        tx: &mut IngressUowTransaction<'_>,
        tenant: &DomainPart,
        configured: &[ConfiguredPluginGrants],
    ) -> Result<GrantSync, IngressUowError> {
        let mut desired = desired_grants(configured);
        // Serialize complete-set reconciliation with other configuration and
        // revocation writers. Grant assertions remain compatible share readers;
        // individual revoked rows still wait for their admission share locks.
        let mut rows = tx
            .transaction_mut()
            .query(ACTIVE_GRANTS_SQL, crate::db_params![tenant.as_str()])
            .await?;
        let mut active = Vec::new();
        while let Some(row) = rows.next().await? {
            active.push(decode_grant(&row)?);
        }
        drop(rows);
        let mut result = GrantSync::default();
        for grant in active {
            if !desired.remove(&(grant.plugin.clone(), grant.scope.clone())) {
                result.revoked += tx
                    .transaction_mut()
                    .execute(REVOKE_GRANT_SQL, revoke_params(grant.grant_id))
                    .await?;
            }
        }
        for (plugin, scope) in desired {
            tx.transaction_mut()
                .execute(INSERT_GRANT_SQL, insert_params(tenant, &plugin, &scope))
                .await?;
            result.inserted += 1;
        }
        tx.transaction_mut()
            .execute(
                PRUNE_BOT_ROOMS_SQL,
                crate::db_params![tenant.as_str(), tenant.as_str()],
            )
            .await?;
        Ok(result)
    }

    /// [`Self::sync_configured`] inside a synchronous write closure.
    pub(crate) fn sync_configured_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        tenant: &DomainPart,
        configured: &[ConfiguredPluginGrants],
    ) -> Result<GrantSync, IngressUowError> {
        let mut desired = desired_grants(configured);
        let mut rows = tx.query(ACTIVE_GRANTS_SQL, crate::db_params![tenant.as_str()])?;
        let mut active = Vec::new();
        while let Some(row) = rows.next_row() {
            active.push(decode_grant(&row)?);
        }
        let mut result = GrantSync::default();
        for grant in active {
            if !desired.remove(&(grant.plugin.clone(), grant.scope.clone())) {
                result.revoked += tx.execute(REVOKE_GRANT_SQL, revoke_params(grant.grant_id))?;
            }
        }
        for (plugin, scope) in desired {
            tx.execute(INSERT_GRANT_SQL, insert_params(tenant, &plugin, &scope))?;
            result.inserted += 1;
        }
        tx.execute(
            PRUNE_BOT_ROOMS_SQL,
            crate::db_params![tenant.as_str(), tenant.as_str()],
        )?;
        Ok(result)
    }

    /// `tenant`'s active send grant of `plugin`.
    pub async fn active_send_grant(
        tx: &mut IngressUowTransaction<'_>,
        tenant: &DomainPart,
        plugin: &PluginId,
    ) -> Result<Option<ExtensionGrantRef>, IngressUowError> {
        let mut rows = tx.transaction_mut().query(
            "SELECT grant_id, plugin_id, scope, room_jid FROM extension_grants WHERE tenant_id = ? AND plugin_id = ? AND scope = 0 AND revoked_at IS NULL",
            crate::db_params![tenant.as_str(), plugin.as_str()],
        ).await?;
        rows.next().await?.as_ref().map(decode_grant).transpose()
    }

    /// `tenant`'s active provider-room grant of `plugin` for `room`.
    pub async fn active_room_grant(
        tx: &mut IngressUowTransaction<'_>,
        tenant: &DomainPart,
        plugin: &PluginId,
        room: &BareJid,
    ) -> Result<Option<ExtensionGrantRef>, IngressUowError> {
        let mut rows = tx.transaction_mut().query(
            "SELECT grant_id, plugin_id, scope, room_jid FROM extension_grants WHERE tenant_id = ? AND plugin_id = ? AND scope = 1 AND room_jid = ? AND revoked_at IS NULL",
            crate::db_params![tenant.as_str(), plugin.as_str(), room.to_string()],
        ).await?;
        rows.next().await?.as_ref().map(decode_grant).transpose()
    }

    /// Hold the exact durable grant against revocation until this UoW commits.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn assert_grant(
        tx: &mut IngressUowTransaction<'_>,
        grant: &ExtensionGrantRef,
    ) -> Result<GrantAssertion, IngressUowError> {
        let mut rows = tx
            .transaction_mut()
            .query(ASSERT_GRANT_SQL, grant_params(grant))
            .await?;
        grant_assertion(rows.next().await?, grant)
    }

    /// [`Self::assert_grant`] inside a synchronous write closure.
    pub fn assert_grant_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        grant: &ExtensionGrantRef,
    ) -> Result<GrantAssertion, IngressUowError> {
        grant_assertion(tx.query_one(ASSERT_GRANT_SQL, grant_params(grant))?, grant)
    }

    /// Hold the requester's account against deletion for this admission.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn assert_requester(
        tx: &mut IngressUowTransaction<'_>,
        requester: &BareJid,
    ) -> Result<GrantAssertion, IngressUowError> {
        let mut rows = tx
            .transaction_mut()
            .query(
                REQUESTER_ACCOUNT_SQL,
                crate::db_params![requester.to_string()],
            )
            .await?;
        if rows.next().await?.is_some() {
            return Ok(GrantAssertion::Asserted);
        }
        drop(rows);
        let mut rows = tx
            .transaction_mut()
            .query(REQUESTER_NATIVE_SQL, crate::db_params![requester.as_str()])
            .await?;
        requester_assertion(rows.next().await?.is_some())
    }

    /// [`Self::assert_requester`] inside a synchronous write closure.
    pub fn assert_requester_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        requester: &BareJid,
    ) -> Result<GrantAssertion, IngressUowError> {
        if tx
            .query_one(
                REQUESTER_ACCOUNT_SQL,
                crate::db_params![requester.to_string()],
            )?
            .is_some()
        {
            return Ok(GrantAssertion::Asserted);
        }
        requester_assertion(
            tx.query_one(REQUESTER_NATIVE_SQL, crate::db_params![requester.as_str()])?
                .is_some(),
        )
    }
}

const ACTIVE_GRANTS_SQL: &str = "SELECT grant_id, plugin_id, scope, room_jid FROM extension_grants WHERE tenant_id = ? AND revoked_at IS NULL ORDER BY grant_id";

const REVOKE_GRANT_SQL: &str =
    "UPDATE extension_grants SET revoked_at = ? WHERE grant_id = ? AND revoked_at IS NULL";

const INSERT_GRANT_SQL: &str = "INSERT INTO extension_grants (grant_id, tenant_id, plugin_id, scope, room_jid, granted_at) VALUES (?, ?, ?, ?, ?, ?)";

// An uninstalled plugin's bot no longer speaks in any of the tenant's rooms.
const PRUNE_BOT_ROOMS_SQL: &str = "DELETE FROM extension_bot_rooms WHERE tenant_id = ? AND plugin_id NOT IN (SELECT plugin_id FROM extension_grants WHERE tenant_id = ? AND revoked_at IS NULL)";

/// The grants the configured plugins call for.
fn desired_grants(
    configured: &[ConfiguredPluginGrants],
) -> HashSet<(PluginId, ExtensionGrantScope)> {
    let mut desired = HashSet::new();
    for config in configured.iter().filter(|config| config.can_send) {
        desired.insert((config.plugin.clone(), ExtensionGrantScope::Send));
        desired.extend(config.provider_rooms.iter().map(|room| {
            (
                config.plugin.clone(),
                ExtensionGrantScope::ProviderRoom(room.clone()),
            )
        }));
    }
    desired
}

fn revoke_params(id: ExtensionGrantId) -> Vec<crate::db::Value> {
    crate::db_params![Utc::now().to_rfc3339(), id.as_uuid().to_string()]
}

fn insert_params(
    tenant: &DomainPart,
    plugin: &PluginId,
    scope: &ExtensionGrantScope,
) -> Vec<crate::db::Value> {
    let (scope, room) = match scope {
        ExtensionGrantScope::Send => (0_i64, None),
        ExtensionGrantScope::ProviderRoom(room) => (1_i64, Some(room.to_string())),
    };
    crate::db_params![
        Uuid::new_v4().to_string(),
        tenant.as_str(),
        plugin.as_str(),
        scope,
        room,
        Utc::now().to_rfc3339()
    ]
}

const ASSERT_GRANT_SQL: &str = "SELECT grant_id, plugin_id, scope, room_jid, CASE WHEN revoked_at IS NULL THEN 0 ELSE 1 END FROM extension_grants WHERE grant_id = ?";

const REQUESTER_ACCOUNT_SQL: &str = "SELECT jid FROM users WHERE jid = ?";

// A native account is keyed by its canonical bare JID, which is the form a
// parsed `BareJid` already has.
const REQUESTER_NATIVE_SQL: &str = "SELECT 1 FROM native_users WHERE jid_key = ?";

fn grant_params(grant: &ExtensionGrantRef) -> Vec<crate::db::Value> {
    crate::db_params![grant.grant_id.as_uuid().to_string()]
}

/// Decide the assertion from the row the grant's id names: it must exist, be
/// unrevoked and equal the grant exactly.
fn grant_assertion(
    row: Option<Row>,
    grant: &ExtensionGrantRef,
) -> Result<GrantAssertion, IngressUowError> {
    let row = row.ok_or(IngressUowError::ExtensionGrantAssertionFailed(
        GrantAssertionFailure::Missing,
    ))?;
    if row.get::<i64>(4)? != 0 {
        return Err(IngressUowError::ExtensionGrantAssertionFailed(
            GrantAssertionFailure::Revoked,
        ));
    }
    if decode_grant(&row)? != *grant {
        return Err(IngressUowError::ExtensionGrantAssertionFailed(
            GrantAssertionFailure::Mismatch,
        ));
    }
    Ok(GrantAssertion::Asserted)
}

/// A requester with neither an account row nor a native account is gone.
fn requester_assertion(native_account_held: bool) -> Result<GrantAssertion, IngressUowError> {
    if native_account_held {
        Ok(GrantAssertion::Asserted)
    } else {
        Err(IngressUowError::ExtensionGrantAssertionFailed(
            GrantAssertionFailure::RequesterGone,
        ))
    }
}

/// Decode storage exactly once before durable authority enters typed code.
fn decode_grant(row: &Row) -> Result<ExtensionGrantRef, IngressUowError> {
    let grant_id = ExtensionGrantId::new(
        row.get::<String>(0)?
            .parse()
            .map_err(|_| IngressUowError::InvalidStoredExtensionGrant)?,
    );
    let plugin = PluginId::try_new(row.get::<String>(1)?)
        .map_err(|_| IngressUowError::InvalidStoredExtensionGrant)?;
    let scope = match (row.get::<i64>(2)?, row.get::<Option<String>>(3)?) {
        (0, None) => ExtensionGrantScope::Send,
        (1, Some(room)) => ExtensionGrantScope::ProviderRoom(
            room.parse()
                .map_err(|_| IngressUowError::InvalidStoredExtensionGrant)?,
        ),
        _ => return Err(IngressUowError::InvalidStoredExtensionGrant),
    };
    Ok(ExtensionGrantRef {
        grant_id,
        plugin,
        scope,
    })
}
