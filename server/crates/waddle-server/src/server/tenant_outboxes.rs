//! The outbox stores the delivery janitors drain, one set per tenant
//! (ADR-0022).
//!
//! The notification, call-teardown and room-effect outboxes live on each
//! tenant's own database once it has [`TenantServices`]. A janitor walks
//! [`served_outboxes`]: the deployment's stores first, because producers that
//! have not moved yet still write there, then one entry per tenant with
//! services of its own, each carrying the tenant's registration, blocking and
//! inbox stores for the drain.

use std::sync::Arc;

use waddle_broker_core::identity::TenantId;
use waddle_xmpp::inbox::storage::InboxStorage;
use waddle_xmpp::mam::MamStorage;
use waddle_xmpp::push::PushSubscriptionStore;
use waddle_xmpp::xep::xep0191::BlockingStorage;

use crate::call_teardown_outbox::CallTeardownOutboxStore;
use crate::db::DatabasePool;
use crate::notification_outbox::NotificationOutboxStore;
use crate::push_display_names::PublishedPushDisplayNameResolver;
use crate::room_effect_outbox::RoomEffectOutboxStore;
use crate::server::routes::websocket::WebSocketState;

/// One tenant's outbox stores and the stores its drain reads beside them.
#[derive(Clone)]
pub(crate) struct ServedOutboxes {
    pub tenant_id: TenantId,
    pub notification_outbox: Arc<NotificationOutboxStore>,
    pub call_teardown_outbox: Arc<CallTeardownOutboxStore>,
    pub room_effect_outbox: Arc<RoomEffectOutboxStore>,
    pub push_store: Arc<dyn PushSubscriptionStore>,
    pub blocking_storage: Arc<dyn BlockingStorage>,
    pub inbox_storage: Arc<dyn InboxStorage>,
    pub mam_storage: Arc<dyn MamStorage>,
}

/// Give each tenant's notification outbox the display-name resolver, which
/// reads the tenant's own stores through the state. Set-once, so calling it
/// every sweep only reaches tenants opened since the last one.
pub(crate) fn attach_tenant_display_names(state: &Arc<WebSocketState>) {
    let default_outbox = &state.deps.protocol.notification_outbox;
    for id in state.deps.app_state.tenant_runtimes.tenant_ids() {
        let Some(runtime) = state.deps.app_state.tenant_runtime(&id) else {
            continue;
        };
        let Some(own) = runtime.own_services() else {
            continue;
        };
        own.notification_outbox
            .attach_push_display_names(Arc::new(PublishedPushDisplayNameResolver::new(state)));
        own.notification_outbox
            .adopt_remote_publisher_from(default_outbox);
    }
}

/// The deployment's stores first, then each tenant with its own services,
/// sorted by tenant. Never empty.
pub(crate) fn served_outboxes(state: &WebSocketState) -> Vec<ServedOutboxes> {
    let protocol = &state.deps.protocol;
    let mut out = vec![ServedOutboxes {
        tenant_id: state.default_tenant().tenant_id().clone(),
        notification_outbox: Arc::clone(&protocol.notification_outbox),
        call_teardown_outbox: Arc::clone(&protocol.call_teardown_outbox),
        room_effect_outbox: Arc::clone(&protocol.room_effect_outbox),
        push_store: Arc::clone(&protocol.push_store),
        blocking_storage: Arc::clone(&protocol.blocking_storage),
        inbox_storage: Arc::clone(&protocol.inbox_storage),
        mam_storage: Arc::clone(&protocol.mam_storage),
    }];
    let mut ids = state.deps.app_state.tenant_runtimes.tenant_ids();
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for id in ids {
        let Some(runtime) = state.deps.app_state.tenant_runtime(&id) else {
            continue;
        };
        let Some(own) = runtime.own_services() else {
            continue;
        };
        // Set-once attachments: the tenant's outbox resolves names from its
        // own stores and publishes to remote services as the deployment's
        // does.
        out.push(ServedOutboxes {
            tenant_id: id,
            notification_outbox: Arc::clone(&own.notification_outbox),
            call_teardown_outbox: Arc::clone(&own.call_teardown_outbox),
            room_effect_outbox: Arc::clone(&own.room_effect_outbox),
            push_store: Arc::clone(&own.push_registration_store) as Arc<dyn PushSubscriptionStore>,
            blocking_storage: runtime.blocking_storage(),
            // The archive and the inbox are the deployment's for every
            // tenant: the ingress authority writes them there.
            inbox_storage: Arc::clone(&protocol.inbox_storage),
            mam_storage: Arc::clone(&protocol.mam_storage),
        });
    }
    out
}

/// Every database a backlog gauge reads: the deployment's first, then each
/// served tenant's own, once each.
pub(crate) fn backlog_dbs(state: &WebSocketState) -> Vec<Arc<DatabasePool>> {
    let mut out = vec![Arc::clone(&state.deps.app_state.db_pool)];
    let mut ids = state.deps.app_state.tenant_runtimes.tenant_ids();
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for id in ids {
        let Some(runtime) = state.deps.app_state.tenant_runtime(&id) else {
            continue;
        };
        if !out.iter().any(|db| Arc::ptr_eq(db, &runtime.db)) {
            out.push(Arc::clone(&runtime.db));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_teardown_outbox::{CallTeardownIntent, TeardownTarget};
    use crate::server::tenant_services::TenantServicesFactory;
    use jid::FullJid;
    use waddle_sfu::{CallGeneration, CallId, ParticipantSid, RoomSid};

    fn intent() -> CallTeardownIntent {
        CallTeardownIntent {
            call_id: CallId::try_new("alice@example.test:call-1").expect("call id"),
            target: TeardownTarget::Participant {
                identity: "alice@example.test/device".parse::<FullJid>().expect("jid"),
                participant_sid: Some(ParticipantSid::try_new("PA_test").expect("sid")),
            },
            generation: Some(CallGeneration::try_from(1).expect("generation")),
            occupant: None,
            unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
            room_sid: Some(RoomSid::try_new("RM_test").expect("room sid")),
            session: None,
        }
    }

    #[tokio::test]
    async fn a_tenant_with_its_own_services_is_swept_beside_the_deployment() {
        let state = crate::server::routes::websocket::tests::create_test_websocket_state().await;
        let tenant = state.default_tenant();

        // On the deployment's objects there is one entry: the deployment's.
        let before = served_outboxes(&state);
        assert_eq!(before.len(), 1);
        assert!(Arc::ptr_eq(
            &before[0].call_teardown_outbox,
            &state.deps.protocol.call_teardown_outbox
        ));
        assert_eq!(backlog_dbs(&state).len(), 1);

        let dir = tempfile::tempdir().expect("tempdir");
        let factory = TenantServicesFactory::new(dir.path());
        state
            .deps
            .app_state
            .open_tenant_services(&factory, tenant.tenant_id())
            .await
            .expect("open tenant services");

        let after = served_outboxes(&state);
        assert_eq!(after.len(), 2, "the deployment's stores and the tenant's");
        assert!(Arc::ptr_eq(
            &after[0].call_teardown_outbox,
            &state.deps.protocol.call_teardown_outbox
        ));
        let own = &after[1];
        assert_eq!(&own.tenant_id, tenant.tenant_id());
        assert!(!Arc::ptr_eq(
            &own.call_teardown_outbox,
            &state.deps.protocol.call_teardown_outbox
        ));
        assert!(!Arc::ptr_eq(
            &own.room_effect_outbox,
            &state.deps.protocol.room_effect_outbox
        ));
        assert_eq!(backlog_dbs(&state).len(), 2);

        // The baseline schema carries every outbox table the stores read.
        own.notification_outbox
            .queue_observation()
            .await
            .expect("notification outbox inventory");
        own.call_teardown_outbox
            .queue_stats()
            .await
            .expect("call teardown stats");
        own.room_effect_outbox
            .queue_depth()
            .await
            .expect("room effect depth");

        // The janitor claims the tenant's own row; the deployment's store is
        // not where it was written, so it holds nothing.
        let id = own
            .call_teardown_outbox
            .enqueue(intent())
            .await
            .expect("enqueue on the tenant database");
        crate::server::session_janitors::run_call_teardown_outbox_sweep(&state, 8).await;
        let job = own
            .call_teardown_outbox
            .find(&id)
            .await
            .expect("find")
            .expect("tenant row");
        // Without an SFU the claimed intent is released for retry, one
        // attempt counted.
        assert_eq!(
            job.attempt_count, 1,
            "the sweep must claim the tenant's intent"
        );
        assert!(state
            .deps
            .protocol
            .call_teardown_outbox
            .find(&id)
            .await
            .expect("find shared")
            .is_none());
        crate::server::session_janitors::run_room_effect_outbox_sweep(&state, 8).await;
    }
}
