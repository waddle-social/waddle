//! First-party XEP-0357 enable/disable: transactional coupling between
//! the Push Service node/device state and the user-server
//! `push_registrations` store.

use crate::db::WriteTransaction;
use jid::BareJid;
use minidom::Element;
use waddle_xmpp::push::{PushError, PushSubscription};
use waddle_xmpp::XmppError;

use super::devices::{count_active_devices_for_node_in_write, validate_len};
use super::nodes::{get_node_in_write, MAX_NODE_ID_LEN};
use super::publish_jobs::{
    cancel_registration_publish_jobs_in_write, registration_publish_job_nodes_in_write,
};
use super::store::{
    lock_node_in_write, lock_owner_in_write, write_committed, DatabasePushServiceStore,
};
use super::types::PushNodeStatus;

fn push_error_to_xmpp_error(error: PushError) -> XmppError {
    match error {
        PushError::StorageError(message)
            if message.contains("provider credential fields are not allowed") =>
        {
            XmppError::bad_request(Some(message))
        }
        other => XmppError::internal(other.to_string()),
    }
}

pub(super) fn ensure_active_registration_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
    push_service_jid: &str,
    node: &str,
) -> Result<(), XmppError> {
    let mut rows = tx
        .query(
            r#"
            SELECT 1
            FROM push_registrations
            WHERE owner_bare_jid = ?
              AND push_service_jid = ?
              AND node = ?
              AND status = ?
            LIMIT 1
            "#,
            crate::db_params![
                owner_bare_jid.to_string(),
                push_service_jid,
                node,
                crate::push_registrations::STATUS_ENABLED,
            ],
        )
        .map_err(|error| XmppError::internal(error.to_string()))?;
    if rows.next_row().is_some() {
        return Ok(());
    }
    Err(XmppError::item_not_found(Some(
        "XEP-0357 registration not active".to_string(),
    )))
}

fn validate_first_party_enable_node_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
    node: &str,
    now_ms: i64,
) -> Result<(), XmppError> {
    if get_node_in_write(tx, node)?.is_none() {
        return Err(XmppError::item_not_found(Some(
            "Push node not found".to_string(),
        )));
    }
    lock_node_in_write(tx, node, now_ms)?;
    let push_node = get_node_in_write(tx, node)?
        .ok_or_else(|| XmppError::internal("Push Service node was not persisted"))?;
    if push_node.owner_bare_jid != *owner_bare_jid {
        return Err(XmppError::forbidden(Some(
            "Push node belongs to another user".to_string(),
        )));
    }
    if push_node.status != PushNodeStatus::Active {
        return Err(XmppError::item_not_found(Some(
            "Push node not active".to_string(),
        )));
    }
    if count_active_devices_for_node_in_write(tx, node)? == 0 {
        return Err(XmppError::bad_request(Some(
            "Push node has no active registered devices".to_string(),
        )));
    }
    Ok(())
}

impl DatabasePushServiceStore {
    pub async fn validate_first_party_enable_node(
        &self,
        owner_bare_jid: &BareJid,
        node: &str,
    ) -> Result<(), XmppError> {
        validate_len("Push Service node", node, MAX_NODE_ID_LEN)?;
        let now_ms = crate::time::now_ms();
        let (owner, node) = (owner_bare_jid.clone(), node.to_owned());
        write_committed(&self.db, move |tx| {
            validate_first_party_enable_node_in_write(tx, &owner, &node, now_ms)
        })
        .await
    }

    pub async fn register_first_party_node_for_owner(
        &self,
        owner_bare_jid: &BareJid,
        service_jid: &str,
        node: &str,
        publish_options: Option<&Element>,
    ) -> Result<(), XmppError> {
        validate_len("Push Service node", node, MAX_NODE_ID_LEN)?;
        // An account enables only its own tenant's Push Service.
        if let Some(own_service) = self.owner_service(owner_bare_jid)? {
            if own_service.as_str() != service_jid {
                return Err(XmppError::forbidden(Some(
                    "Push Service belongs to another tenant".to_string(),
                )));
            }
        }
        self.ensure_xep0060_push_node_for_owner(owner_bare_jid, node)
            .await?;
        let now_ms = crate::time::now_ms();
        let subscription = PushSubscription {
            user_jid: owner_bare_jid.to_string(),
            service_jid: service_jid.to_string(),
            node: Some(node.to_string()),
            publish_options: publish_options.cloned(),
            endpoint: None,
            p256dh: None,
            auth_key: None,
        };
        let (owner, node) = (owner_bare_jid.clone(), node.to_owned());
        write_committed(&self.db, move |tx| {
            lock_owner_in_write(tx, &owner, now_ms)?;
            validate_first_party_enable_node_in_write(tx, &owner, &node, now_ms)?;
            crate::push_registrations::register_subscription_in_write(tx, &subscription)
                .map_err(push_error_to_xmpp_error)
        })
        .await
    }

    pub async fn remove_registered_nodes_for_owner(
        &self,
        owner_bare_jid: &BareJid,
        service_jid: &str,
        node: Option<&str>,
    ) -> Result<u64, XmppError> {
        let service: BareJid = service_jid
            .parse()
            .map_err(|_| XmppError::bad_request(Some("invalid push service JID".to_string())))?;
        if let Some(node) = node {
            validate_len("Push Service node", node, MAX_NODE_ID_LEN)?;
        }
        let now_ms = crate::time::now_ms();
        let (owner, service_raw, node) = (
            owner_bare_jid.clone(),
            service_jid.to_owned(),
            node.map(str::to_owned),
        );
        let (removed, revoked) = write_committed(&self.db, move |tx| {
            remove_registered_nodes_in_write(
                tx,
                &owner,
                &service,
                &service_raw,
                node.as_deref(),
                now_ms,
            )
        })
        .await?;
        if revoked {
            super::publish_jobs::record_registration_revoked();
        }
        Ok(removed)
    }
}

/// The removed registration count, and whether anything was revoked.
fn remove_registered_nodes_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner_bare_jid: &BareJid,
    service: &BareJid,
    service_jid: &str,
    node: Option<&str>,
    now_ms: i64,
) -> Result<(u64, bool), XmppError> {
    lock_owner_in_write(tx, owner_bare_jid, now_ms)?;

    let registered_nodes = crate::push_registrations::registered_nodes_for_disable_in_write(
        tx,
        owner_bare_jid,
        service_jid,
        node,
    )
    .map_err(push_error_to_xmpp_error)?;
    let mut registered_push_nodes = registered_nodes
        .iter()
        .filter(|node| !node.is_empty())
        .cloned()
        .collect::<Vec<_>>();
    registered_push_nodes.extend(registration_publish_job_nodes_in_write(
        tx,
        owner_bare_jid,
        service,
        node,
    )?);
    registered_push_nodes.sort();
    registered_push_nodes.dedup();
    let mut retired_provider = 0;
    for node in &registered_push_nodes {
        // A legacy registration may name an unprovisioned or another
        // owner's node. Only this owner's provider lifecycle is held
        // stable by our owner lock; do not create an FK-backed lock for
        // absent state or cross another owner's lifecycle boundary.
        if get_node_in_write(tx, node)?
            .is_some_and(|provider| provider.owner_bare_jid == *owner_bare_jid)
        {
            lock_node_in_write(tx, node, now_ms)?;
        }
        retired_provider +=
            cancel_registration_publish_jobs_in_write(tx, owner_bare_jid, service, node)?;
    }
    let retired_outbox = crate::notification_outbox::retire_registration_outbox_in_write(
        tx,
        owner_bare_jid,
        Some(service),
        node,
    )
    .map_err(|error| XmppError::internal(error.to_string()))?;
    let removed = crate::push_registrations::remove_subscription_in_write(
        tx,
        owner_bare_jid,
        service_jid,
        node,
    )
    .map_err(push_error_to_xmpp_error)?;
    Ok((
        removed,
        removed > 0 || retired_provider > 0 || retired_outbox > 0,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use waddle_xmpp::push::PushSubscriptionStore;

    use crate::push_service::test_support::{
        notification_item, owner, publish_options_with_field, store,
    };
    use crate::push_service::{PushDevicePlatform, PushDeviceRegistration};

    #[tokio::test]
    async fn first_party_disable_rolls_back_when_registration_delete_fails() {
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
        let registration_store =
            crate::push_registrations::DatabasePushRegistrationStore::try_new(store.database())
                .await
                .expect("registration store");
        registration_store
            .register(PushSubscription {
                user_jid: owner.to_string(),
                service_jid: "push.example.com".to_string(),
                node: Some(node.node().to_string()),
                publish_options: Some(publish_options_with_field("secret", "server-secret")),
                endpoint: None,
                p256dh: None,
                auth_key: None,
            })
            .await
            .expect("registration");
        store
            .execute(
                r#"
                CREATE TRIGGER fail_push_registration_delete
                BEFORE DELETE ON push_registrations
                BEGIN
                    SELECT RAISE(ABORT, 'forced push registration delete failure');
                END
                "#,
                (),
            )
            .await
            .expect("failure trigger");

        store
            .remove_registered_nodes_for_owner(&owner, "push.example.com", Some(node.node()))
            .await
            .expect_err("forced delete failure should abort first-party disable transaction");

        let active_node = store
            .get_node_for_owner(&owner, node.node())
            .await
            .expect("active node lookup")
            .expect("node should remain active after rollback");
        let active_device = store
            .get_device_for_owner_on_node(&owner, node.node(), "web-1")
            .await
            .expect("device lookup")
            .expect("device should remain after rollback");
        let registrations = registration_store
            .get_for_user(&owner.to_string())
            .await
            .expect("registrations");
        let publish = store
            .publish_notification_from_user_server(
                node.node(),
                &notification_item("after-disable-rollback"),
                &owner,
            )
            .await
            .expect("push node remains usable after rollback");

        assert_eq!(active_node.status, PushNodeStatus::Active);
        assert_eq!(
            active_device.provider_endpoint(),
            Some("https://push.example.com/endpoint")
        );
        assert_eq!(active_device.provider_token(), Some("provider-secret"));
        assert_eq!(active_device.provider_key_material(), Some("provider-key"));
        assert_eq!(registrations.len(), 1);
        assert_eq!(registrations[0].node.as_deref(), Some(node.node()));
        assert_eq!(publish.attempted_devices(), 1);
    }

    #[tokio::test]
    async fn first_party_disable_preserves_device_state_and_retires_queued_jobs() {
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
        let registration_store =
            crate::push_registrations::DatabasePushRegistrationStore::try_new(store.database())
                .await
                .expect("registration store");
        registration_store
            .register(PushSubscription {
                user_jid: owner.to_string(),
                service_jid: "push.example.com".to_string(),
                node: Some(node.node().to_string()),
                publish_options: Some(publish_options_with_field("secret", "server-secret")),
                endpoint: None,
                p256dh: None,
                auth_key: None,
            })
            .await
            .expect("registration");
        store
            .enqueue_notification_publish_job_from_user_server_with_publish_options(
                node.node(),
                &notification_item("stale-before-disable"),
                &owner,
                Some("push.example.com"),
                None,
            )
            .await
            .expect("enqueue stale job");

        let removed = store
            .remove_registered_nodes_for_owner(&owner, "push.example.com", Some(node.node()))
            .await
            .expect("remove first-party registration");
        let active_node = store
            .get_node_for_owner(&owner, node.node())
            .await
            .expect("node lookup")
            .expect("node remains active");
        let active_device = store
            .get_device_for_owner_on_node(&owner, node.node(), "web-1")
            .await
            .expect("device lookup")
            .expect("device remains provisioned");
        let registrations = registration_store
            .get_for_user(&owner.to_string())
            .await
            .expect("registrations");
        let reactivated = store.ensure_node(&owner, "web").await.expect("same node");
        store
            .upsert_device(
                &owner,
                PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test"),
            )
            .await
            .expect("device refresh");
        let drained = store
            .drain_queued_notification_publish_jobs(16)
            .await
            .expect("drain after disable");

        assert_eq!(removed, 1);
        assert_eq!(active_node.status, PushNodeStatus::Active);
        assert_eq!(reactivated.node(), node.node());
        assert_eq!(
            active_device.provider_endpoint(),
            Some("https://push.example.com/endpoint")
        );
        assert_eq!(active_device.provider_token(), Some("provider-secret"));
        assert_eq!(active_device.provider_key_material(), Some("provider-key"));
        assert!(registrations.is_empty());
        assert!(store
            .queued_publish_jobs()
            .await
            .expect("queued")
            .is_empty());
        assert!(drained.is_empty());
    }
}
