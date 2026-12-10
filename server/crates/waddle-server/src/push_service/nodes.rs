//! Push node lifecycle: one node per `(owner, app-id)`, quotas,
//! disable/reactivate, and retained-disabled-node pruning.

use crate::db::Row;
use crate::db::Value;
use crate::db::WriteTransaction;
use jid::BareJid;
use waddle_xmpp::XmppError;

use super::devices::validate_len;
use super::store::{
    database_error, lock_node_in_write, lock_owner_in_write, write_committed,
    DatabasePushServiceStore,
};
use super::types::{
    PushNodeStatus, PushServiceNode, DEVICE_STATUS_DISABLED, NODE_STATUS_ACTIVE,
    NODE_STATUS_DISABLED,
};

pub(super) const MAX_PUSH_NODES_PER_OWNER: i64 = 16;

pub(super) const MAX_RETAINED_DISABLED_NODES_PER_OWNER: i64 = 64;

pub(super) const MAX_APP_ID_LEN: usize = 128;

pub(super) const MAX_NODE_ID_LEN: usize = 256;

pub(super) fn get_node_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    node: &str,
) -> Result<Option<PushServiceNode>, XmppError> {
    let mut rows = tx
        .query(
            r#"
            SELECT node, owner_bare_jid, app_id, status, created_at_ms, updated_at_ms
            FROM push_nodes
            WHERE node = ?
            "#,
            crate::db_params![node],
        )
        .map_err(|error| XmppError::internal(error.to_string()))?;
    let Some(row) = rows.next_row() else {
        return Ok(None);
    };
    Ok(Some(decode_node(&row)?))
}

fn get_node_for_owner_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
    node: &str,
) -> Result<Option<PushServiceNode>, XmppError> {
    let Some(push_node) = get_node_in_write(tx, node)? else {
        return Ok(None);
    };
    if push_node.owner_bare_jid == *owner_bare_jid {
        Ok(Some(push_node))
    } else {
        Ok(None)
    }
}

fn find_node_by_owner_app_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
    app_id: &str,
) -> Result<Option<PushServiceNode>, XmppError> {
    let mut rows = tx
        .query(
            r#"
            SELECT node, owner_bare_jid, app_id, status, created_at_ms, updated_at_ms
            FROM push_nodes
            WHERE owner_bare_jid = ? AND app_id = ?
            "#,
            crate::db_params![owner_bare_jid.to_string(), app_id],
        )
        .map_err(|error| XmppError::internal(error.to_string()))?;
    let Some(row) = rows.next_row() else {
        return Ok(None);
    };
    Ok(Some(decode_node(&row)?))
}

fn count_active_nodes_for_owner_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
) -> Result<i64, XmppError> {
    let mut rows = tx
        .query(
            "SELECT COUNT(*) FROM push_nodes WHERE owner_bare_jid = ? AND status = ?",
            crate::db_params![owner_bare_jid.to_string(), NODE_STATUS_ACTIVE],
        )
        .map_err(|error| XmppError::internal(error.to_string()))?;
    let row = rows
        .next_row()
        .ok_or_else(|| XmppError::internal("Push node count query returned no row"))?;
    row.get(0)
        .map_err(|error| XmppError::internal(error.to_string()))
}

fn node_names_for_owner_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
) -> Result<Vec<String>, XmppError> {
    let mut rows = tx
        .query(
            r#"
            SELECT node
            FROM push_nodes
            WHERE owner_bare_jid = ?
            ORDER BY node ASC
            "#,
            crate::db_params![owner_bare_jid.to_string()],
        )
        .map_err(|error| XmppError::internal(error.to_string()))?;
    let mut nodes = Vec::new();
    while let Some(row) = rows.next_row() {
        nodes.push(
            row.get(0)
                .map_err(|error| XmppError::internal(error.to_string()))?,
        );
    }
    Ok(nodes)
}

fn prune_disabled_nodes_for_owner_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
    local_service: Option<&BareJid>,
    retain: i64,
) -> Result<(), XmppError> {
    let mut rows = tx
        .query(
            r#"
            SELECT node
            FROM push_nodes
            WHERE owner_bare_jid = ? AND status = ?
            ORDER BY updated_at_ms DESC, node DESC
            "#,
            crate::db_params![owner_bare_jid.to_string(), NODE_STATUS_DISABLED],
        )
        .map_err(|error| XmppError::internal(error.to_string()))?;
    let mut seen = 0_i64;
    let mut stale_nodes = Vec::new();
    while let Some(row) = rows.next_row() {
        seen += 1;
        if seen > retain {
            stale_nodes.push(
                row.get::<String>(0)
                    .map_err(|error| XmppError::internal(error.to_string()))?,
            );
        }
    }
    drop(rows);
    let guard_local_registrations = local_service.is_some()
        && crate::push_registrations::registration_table_exists_in_write(tx)
            .map_err(|error| XmppError::internal(error.to_string()))?;
    let registration_guard = if guard_local_registrations {
        "AND NOT EXISTS (SELECT 1 FROM push_registrations r WHERE r.owner_bare_jid = push_nodes.owner_bare_jid AND r.node = push_nodes.node AND r.push_service_jid = ? AND r.status = 'enabled')"
    } else {
        ""
    };
    for node in stale_nodes {
        // Automatic retention never revokes registrations or settles accepted
        // work. Keep legacy enabled local targets until explicit retirement;
        // existing provider guards preserve claims, uncertainty and history.
        let mut params = crate::db_params![
            owner_bare_jid.to_string(),
            node,
            NODE_STATUS_DISABLED,
            crate::time::now_ms().saturating_sub(8 * 24 * 60 * 60 * 1_000)
        ];
        if guard_local_registrations {
            params.push(Value::from(local_service.map(ToString::to_string)));
        }
        tx.execute(
            &format!("DELETE FROM push_nodes WHERE owner_bare_jid = ? AND node = ? AND status = ? AND NOT EXISTS (SELECT 1 FROM push_publish_jobs WHERE push_publish_jobs.node = push_nodes.node AND (push_publish_jobs.status IN ('queued', 'in-progress') OR (push_publish_jobs.uncertain_send = 1 AND push_publish_jobs.terminal_disposition IS NULL) OR push_publish_jobs.ancestry_job_id IS NOT NULL OR push_publish_jobs.updated_at_ms > ?)) {registration_guard}"),
            params,
        )
        .map_err(|error| XmppError::internal(error.to_string()))?;
    }
    Ok(())
}

fn validate_app_id(app_id: &str) -> Result<(), XmppError> {
    if app_id.is_empty() {
        return Err(XmppError::bad_request(Some(
            "Push Service app-id is required".to_string(),
        )));
    }
    validate_len("Push Service app-id", app_id, MAX_APP_ID_LEN)
}

pub(super) fn ensure_node_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
    app_id: &str,
    now_ms: i64,
    local_service: Option<&BareJid>,
) -> Result<PushServiceNode, XmppError> {
    validate_app_id(app_id)?;
    lock_owner_in_write(tx, owner_bare_jid, now_ms)?;
    if let Some(node) = find_node_by_owner_app_in_write(tx, owner_bare_jid, app_id)? {
        if node.status == PushNodeStatus::Active {
            return Ok(node);
        }
        if count_active_nodes_for_owner_in_write(tx, owner_bare_jid)? >= MAX_PUSH_NODES_PER_OWNER {
            return Err(XmppError::bad_request(Some(format!(
                "Push Service active node quota exceeded; max {MAX_PUSH_NODES_PER_OWNER} active nodes per owner"
            ))));
        }
        tx.execute(
            r#"
            UPDATE push_nodes
            SET status = ?, updated_at_ms = ?
            WHERE node = ?
            "#,
            crate::db_params![PushNodeStatus::Active.as_str(), now_ms, node.node()],
        )
        .map_err(|error| XmppError::internal(error.to_string()))?;
        return get_node_in_write(tx, node.node())?
            .ok_or_else(|| XmppError::internal("Push Service node was not persisted"));
    }
    prune_disabled_nodes_for_owner_in_write(
        tx,
        owner_bare_jid,
        local_service,
        MAX_RETAINED_DISABLED_NODES_PER_OWNER,
    )?;
    if count_active_nodes_for_owner_in_write(tx, owner_bare_jid)? >= MAX_PUSH_NODES_PER_OWNER {
        return Err(XmppError::bad_request(Some(format!(
            "Push Service active node quota exceeded; max {MAX_PUSH_NODES_PER_OWNER} active nodes per owner"
        ))));
    }

    let node_name = format!("urn:waddle:push-node:{}", uuid::Uuid::new_v4());
    tx.execute(
        r#"
        INSERT INTO push_nodes (
            node,
            owner_bare_jid,
            app_id,
            status,
            created_at_ms,
            updated_at_ms
        ) VALUES (?, ?, ?, ?, ?, ?)
        ON CONFLICT(owner_bare_jid, app_id) DO NOTHING
        "#,
        crate::db_params![
            node_name,
            owner_bare_jid.to_string(),
            app_id,
            PushNodeStatus::Active.as_str(),
            now_ms,
            now_ms,
        ],
    )
    .map_err(|error| XmppError::internal(error.to_string()))?;

    find_node_by_owner_app_in_write(tx, owner_bare_jid, app_id)?
        .ok_or_else(|| XmppError::internal("Push Service node was not persisted"))
}

fn decode_node(row: &Row) -> Result<PushServiceNode, XmppError> {
    let owner_bare_jid: String = row
        .get(1)
        .map_err(|error| XmppError::internal(error.to_string()))?;
    Ok(PushServiceNode {
        node: row
            .get(0)
            .map_err(|error| XmppError::internal(error.to_string()))?,
        owner_bare_jid: owner_bare_jid.parse().map_err(|error| {
            XmppError::internal(format!("Invalid stored push owner JID: {error}"))
        })?,
        app_id: row
            .get(2)
            .map_err(|error| XmppError::internal(error.to_string()))?,
        status: PushNodeStatus::parse(
            &row.get::<String>(3)
                .map_err(|error| XmppError::internal(error.to_string()))?,
        )?,
        created_at_ms: row
            .get(4)
            .map_err(|error| XmppError::internal(error.to_string()))?,
        updated_at_ms: row
            .get(5)
            .map_err(|error| XmppError::internal(error.to_string()))?,
    })
}

impl DatabasePushServiceStore {
    pub async fn ensure_node(
        &self,
        owner_bare_jid: &BareJid,
        app_id: &str,
    ) -> Result<PushServiceNode, XmppError> {
        let service = self.owner_service(owner_bare_jid)?;
        let now_ms = crate::time::now_ms();
        let (owner, app_id) = (owner_bare_jid.clone(), app_id.to_owned());
        let node = write_committed(&self.db, move |tx| {
            ensure_node_in_write(tx, &owner, &app_id, now_ms, service.as_ref())
        })
        .await?;
        self.ensure_xep0060_push_node_for_owner(owner_bare_jid, node.node())
            .await?;
        Ok(node)
    }

    pub async fn get_node(&self, node: &str) -> Result<Option<PushServiceNode>, XmppError> {
        let mut rows = self
            .query(
                r#"
                SELECT node, owner_bare_jid, app_id, status, created_at_ms, updated_at_ms
                FROM push_nodes
                WHERE node = ?
                "#,
                crate::db_params![node],
            )
            .await?;
        let Some(row) = rows
            .next()
            .await
            .map_err(|error| XmppError::internal(error.to_string()))?
        else {
            return Ok(None);
        };
        Ok(Some(decode_node(&row)?))
    }

    pub async fn get_node_for_owner(
        &self,
        owner_bare_jid: &BareJid,
        node: &str,
    ) -> Result<Option<PushServiceNode>, XmppError> {
        let mut rows = self
            .query(
                r#"
                SELECT node, owner_bare_jid, app_id, status, created_at_ms, updated_at_ms
                FROM push_nodes
                WHERE owner_bare_jid = ? AND node = ? AND status = ?
                "#,
                crate::db_params![owner_bare_jid.to_string(), node, NODE_STATUS_ACTIVE],
            )
            .await?;
        let Some(row) = rows
            .next()
            .await
            .map_err(|error| XmppError::internal(error.to_string()))?
        else {
            return Ok(None);
        };
        Ok(Some(decode_node(&row)?))
    }

    pub async fn list_node_names_for_owner(
        &self,
        owner_bare_jid: &BareJid,
    ) -> Result<Vec<String>, XmppError> {
        let mut rows = self
            .query(
                r#"
                SELECT node
                FROM push_nodes
                WHERE owner_bare_jid = ? AND status = ?
                ORDER BY node ASC
                "#,
                crate::db_params![owner_bare_jid.to_string(), NODE_STATUS_ACTIVE],
            )
            .await?;
        let mut nodes = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|error| XmppError::internal(error.to_string()))?
        {
            nodes.push(
                row.get(0)
                    .map_err(|error| XmppError::internal(error.to_string()))?,
            );
        }
        Ok(nodes)
    }

    pub async fn disable_nodes_for_owner(
        &self,
        owner_bare_jid: &BareJid,
        node: Option<&str>,
    ) -> Result<u64, XmppError> {
        if let Some(node) = node {
            validate_len("Push Service node", node, MAX_NODE_ID_LEN)?;
        }
        let now_ms = crate::time::now_ms();
        // An account whose tenant cannot be resolved has no registration
        // at any tenant's service to retire; its own nodes still disable.
        let service = self.owner_service(owner_bare_jid).ok().flatten();
        let (owner, node) = (owner_bare_jid.clone(), node.map(str::to_owned));
        let (affected_devices, revoked) = write_committed(&self.db, move |tx| {
            disable_nodes_in_write(tx, &owner, node.as_deref(), service.as_ref(), now_ms)
        })
        .await?;
        if revoked {
            super::publish_jobs::record_registration_revoked();
        }
        Ok(affected_devices)
    }
}

/// Retire the host-owned outbox rows and registrations of `owner` at the
/// configured `service`. Only that service can authorize their retirement;
/// standalone stores own provider state only.
fn retire_host_registrations_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
    service: Option<&BareJid>,
    node: Option<&str>,
) -> Result<(u64, u64), XmppError> {
    let Some(service) = service else {
        return Ok((0, 0));
    };
    let retired_outbox = crate::notification_outbox::retire_registration_outbox_in_write(
        tx,
        owner_bare_jid,
        Some(service),
        node,
    )
    .map_err(|error| XmppError::internal(error.to_string()))?;
    let retired_registrations = crate::push_registrations::disable_node_registrations_in_write(
        tx,
        owner_bare_jid,
        service,
        node,
    )
    .map_err(|error| XmppError::internal(error.to_string()))?;
    Ok((retired_outbox, retired_registrations))
}

/// The affected device count, and whether anything was revoked.
fn disable_nodes_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
    node: Option<&str>,
    service: Option<&BareJid>,
    now_ms: i64,
) -> Result<(u64, bool), XmppError> {
    lock_owner_in_write(tx, owner_bare_jid, now_ms)?;
    let nodes = match node {
        Some(node) => {
            if get_node_for_owner_in_write(tx, owner_bare_jid, node)?.is_none() {
                let (retired_outbox, retired_registrations) =
                    retire_host_registrations_in_write(tx, owner_bare_jid, service, Some(node))?;
                return Ok((0, retired_outbox > 0 || retired_registrations > 0));
            }
            vec![node.to_string()]
        }
        None => node_names_for_owner_in_write(tx, owner_bare_jid)?,
    };

    let mut affected_devices = 0;
    let mut affected_nodes = 0;
    let mut retired_provider = 0;
    for node in &nodes {
        lock_node_in_write(tx, node, now_ms)?;
        affected_devices += tx
            .execute(
                r#"
                UPDATE push_devices
                SET status = ?,
                    provider_endpoint = NULL,
                    provider_token = NULL,
                    provider_key_material = NULL,
                    provider_auth = NULL,
                    last_error = ?,
                    updated_at_ms = ?
                WHERE node = ? AND (status <> 'disabled' OR provider_endpoint IS NOT NULL OR provider_token IS NOT NULL OR provider_key_material IS NOT NULL OR provider_auth IS NOT NULL)
                "#,
                crate::db_params![
                    DEVICE_STATUS_DISABLED,
                    "disabled via Push Service admin",
                    now_ms,
                    node,
                ],
            )
            .map_err(database_error)?;
        affected_nodes += tx
            .execute(
                r#"
                UPDATE push_nodes
                SET status = ?, updated_at_ms = ?
                WHERE node = ? AND status <> 'disabled'
                "#,
                crate::db_params![PushNodeStatus::Disabled.as_str(), now_ms, node.clone()],
            )
            .map_err(database_error)?;
        retired_provider += super::publish_jobs::cancel_retryable_publish_jobs_for_node_in_write(
            tx,
            owner_bare_jid,
            node,
        )?;
    }

    let (retired_outbox, retired_registrations) =
        retire_host_registrations_in_write(tx, owner_bare_jid, service, node)?;
    let revoked = affected_nodes > 0
        || affected_devices > 0
        || retired_provider > 0
        || retired_outbox > 0
        || retired_registrations > 0;
    Ok((affected_devices, revoked))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::push_service::test_support::{
        assert_item_not_found, notification_item, owner, store,
    };
    use crate::push_service::{PushDevicePlatform, PushDeviceRegistration};

    #[tokio::test]
    async fn node_quota_counts_active_nodes_not_retired_nodes() {
        let store = store().await;
        let owner = owner();
        for idx in 0..MAX_PUSH_NODES_PER_OWNER {
            let node = store
                .ensure_node(&owner, &format!("app-{idx}"))
                .await
                .expect("node within quota");
            store
                .disable_nodes_for_owner(&owner, Some(node.node()))
                .await
                .expect("disable retained node");
        }

        let fresh = store
            .ensure_node(&owner, "app-after-retired-quota")
            .await
            .expect("retired disabled nodes must not permanently exhaust active quota");

        assert_eq!(fresh.status, PushNodeStatus::Active);
    }

    #[tokio::test]
    async fn disable_nodes_for_owner_disables_node_and_clears_provider_credentials() {
        let store = store().await;
        let owner = owner();
        let node = store.ensure_node(&owner, "web").await.expect("push node");
        store
            .upsert_device(
                &owner,
                PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test")
                    .with_provider_endpoint(Some("https://push.example.com/endpoint".to_string()))
                    .with_provider_token(Some("provider-secret".to_string()))
                    .with_provider_key_material(Some("provider-key".to_string())),
            )
            .await
            .expect("device");

        assert_eq!(
            store
                .disable_nodes_for_owner(&owner, Some(node.node()))
                .await
                .expect("disable node"),
            1
        );

        let disabled_node = store
            .get_node(node.node())
            .await
            .expect("node lookup")
            .expect("node");
        let disabled_device = store
            .get_device_for_owner_on_node(&owner, node.node(), "web-1")
            .await
            .expect("device lookup")
            .expect("device");
        let publish_err = store
            .publish_notification_from_user_server(
                node.node(),
                &notification_item("disabled-node"),
                &owner,
            )
            .await
            .expect_err("disabled node rejects publish");

        assert_eq!(disabled_node.status, PushNodeStatus::Disabled);
        assert_eq!(disabled_device.provider_endpoint(), None);
        assert_eq!(disabled_device.provider_token(), None);
        assert_eq!(disabled_device.provider_key_material(), None);
        assert!(matches!(
            publish_err,
            XmppError::Stanza {
                condition: waddle_xmpp::StanzaErrorCondition::ItemNotFound,
                ..
            }
        ));
        assert_item_not_found(
            store
                .upsert_device(
                    &owner,
                    PushDeviceRegistration::new(
                        "web-2",
                        node.node(),
                        PushDevicePlatform::Web,
                        "test",
                    )
                    .with_provider_token(Some("stale-secret".to_string())),
                )
                .await
                .expect_err("disabled node rejects stale device registration"),
        );

        let reenabled_node = store
            .ensure_node(&owner, "web")
            .await
            .expect("reenable node");
        let publish_result = store
            .publish_notification_from_user_server(
                reenabled_node.node(),
                &notification_item("reenabled-node"),
                &owner,
            )
            .await
            .expect("reenabled publish");

        assert_eq!(reenabled_node.node(), node.node());
        assert_eq!(publish_result.attempted_devices(), 0);
    }
}
