use crate::db::actor::DbExecute;
use crate::metrics::LocalDepartureRetryOutcome;
use crate::node_lifecycle::CriticalNodeFailure;
use crate::node_lifecycle::NodeLifecycle;
use crate::notification_outbox::NotificationDrainDeps;
use crate::pending_delivery::PendingRecovery;
use crate::sm_promotion::PromotionBatchGuard;
use crate::sm_promotion::PromotionSessionGuard;
use crate::sm_promotion::TerminalOverflowPromotionDeps;
use std::collections::HashMap;
use std::collections::HashSet;
mod ingress_custody;
pub(crate) use ingress_custody::run_ingress_custody_sweep;

use crate::room_policy::RoomRegistryActorPolicy;
use crate::server::routes;
use crate::server::routes::websocket::WebSocketState;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn, Instrument};
use waddle_xmpp::muc::room_actor::LeaveSessionSelector;

use waddle_xmpp::telemetry::attributes::{Janitor, MetricAttribute, SweepOutcome};

/// One SM-expiry sweep pass. `pub(crate)` so regression tests can drive the
/// janitor's retry convergence directly instead of waiting on the interval.
#[cfg(test)]
pub(crate) async fn run_sm_expiry_sweep(state: &Arc<WebSocketState>) {
    run_sm_expiry_sweep_with_custody_cursor(state, &mut None).await;
}

#[cfg(test)]
mod sm_retry_budget_tests {
    use super::run_sm_retries_with_budget;

    #[tokio::test(start_paused = true)]
    async fn a_stalled_hydration_retry_does_not_starve_release_retry() {
        let release_polled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release_observer = release_polled.clone();
        let completed = run_sm_retries_with_budget(
            std::time::Duration::from_secs(5),
            std::future::pending(),
            async move {
                release_observer.store(true, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await;

        assert!(!completed);
        assert!(release_polled.load(std::sync::atomic::Ordering::SeqCst));
    }
}

#[cfg(test)]
mod sm_expiry_tests {
    use super::run_sm_expiry_sweep;
    use crate::server::routes::websocket::tests::{
        create_test_websocket_state, register_test_connection, snapshot_room,
    };
    use jid::{BareJid, FullJid};
    use tokio::sync::mpsc;
    use waddle_xmpp::muc::room_actor::{GetSnapshot, JoinAffiliationGrant, JoinWithAffiliation};
    use waddle_xmpp::muc::room_registry_actor::CreateRoom;
    use waddle_xmpp::muc::RoomConfig;
    use waddle_xmpp::stream_management::{DetachedSession, SmSessionRegistry};
    use waddle_xmpp::Affiliation;
    use waddle_xmpp_core::OccupancySessionGeneration;

    fn room(local: &str) -> BareJid {
        format!("{local}@muc.example.com")
            .parse()
            .expect("room jid")
    }

    fn full_jid(value: &str) -> FullJid {
        value.parse().expect("full jid")
    }

    fn expired_detached_session(
        stream_id: &str,
        jid: FullJid,
        occupancy_session: OccupancySessionGeneration,
    ) -> DetachedSession {
        DetachedSession {
            promotion_custody:
                waddle_xmpp::stream_management::PromotionCaptureCustody::never_claimed(),
            stream_id: stream_id.to_string(),
            user_id: jid.to_bare().to_string(),
            jid,
            occupancy_session,
            inbound_count: 0,
            outbound_count: 0,
            last_acked: 0,
            replay_gap_through: None,
            unacked_stanzas: Vec::new(),
            max_resume_time: Some(0),
            detached_at: std::time::Instant::now(),
            carbons_enabled: false,
            roster_interested: false,
            blocklist_interested: false,
            presence_available: false,
            presence_show: None,
            presence_status: None,
            presence_priority: 0,
            presence_payloads: Vec::new(),
            pending_subscribes_flushed: false,
        }
    }

    async fn join_member_with_generation(
        state: &crate::server::routes::websocket::WebSocketState,
        room_jid: &BareJid,
        jid: &FullJid,
        nick: &str,
        generation: OccupancySessionGeneration,
    ) {
        let actor = match state
            .deps
            .protocol
            .room_registry
            .ask(waddle_xmpp::muc::room_registry_actor::GetRoom {
                room_jid: room_jid.clone(),
            })
            .await
            .expect("get room")
        {
            Some(actor) => actor,
            None => state
                .deps
                .protocol
                .room_registry
                .ask(CreateRoom {
                    room_jid: room_jid.clone(),
                    waddle_id: "w".to_string(),
                    channel_id: "c".to_string(),
                    config: RoomConfig::default(),
                })
                .await
                .expect("create room"),
        };
        let admission_revision = actor
            .ask(GetSnapshot)
            .await
            .expect("snapshot before join")
            .admission_revision;
        actor
            .ask(JoinWithAffiliation {
                joiner_domain: waddle_xmpp::muc::room_actor::JoinerDomain::Unresolved,
                sender_jid: jid.clone(),
                nick: nick.to_string(),
                affiliation_grant: JoinAffiliationGrant::Resolver(Affiliation::Member),
                local_domain: "example.com".to_string(),
                admission_revision,
                session: generation,
            })
            .await
            .expect("join occupant");
    }

    #[tokio::test]
    async fn retirement_timeout_does_not_skip_unattempted_page_suffix() {
        let state = create_test_websocket_state().await;
        let first = waddle_xmpp::pending_delivery::SmSessionId::new("a-blocked-retirement");
        let second = waddle_xmpp::pending_delivery::SmSessionId::new("b-ready-retirement");
        for stream in [&first, &second] {
            state
                .deps
                .protocol
                .ingress
                .enroll_stream(stream)
                .await
                .expect("enroll");
        }
        let stalled = state.deps.protocol.ingress.block_test_stream(&first).await;
        assert!(!super::run_ingress_retirement_sweep(&state).await);
        // The first retirement still cannot progress, but the untouched suffix can.
        assert!(super::run_ingress_retirement_sweep(&state).await);
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&second)
            .await
            .expect("second retired")
            .is_none());
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&first)
            .await
            .expect("first retained")
            .is_some());
        drop(stalled);
        assert!(super::run_ingress_retirement_sweep(&state).await);
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&first)
            .await
            .expect("wrapped retry retired")
            .is_none());
    }

    #[tokio::test]
    async fn orphan_scan_preserves_persisted_sessions_missing_from_local_restore() {
        use waddle_xmpp::stream_management::persistence::{
            InMemorySmPersistence, SmPersistenceStorage,
        };
        use waddle_xmpp::stream_management::InMemorySmSessionRegistry;
        let persistence = std::sync::Arc::new(InMemorySmPersistence::new());
        let original = InMemorySmSessionRegistry::new().with_persistence(persistence.clone());
        let stream = waddle_xmpp::pending_delivery::SmSessionId::new("unhydrated-ingress");
        original
            .store_session(expired_detached_session(
                stream.as_str(),
                full_jid("alice@example.com/web"),
                OccupancySessionGeneration::mint(),
            ))
            .await
            .expect("persist detached session");
        let unhydrated = std::sync::Arc::new(
            InMemorySmSessionRegistry::new().with_persistence(persistence.clone()),
        );
        let state =
            crate::server::routes::websocket::tests::create_test_websocket_state_with_sm_registry(
                unhydrated,
            )
            .await;
        state
            .deps
            .protocol
            .ingress
            .enroll_stream(&stream)
            .await
            .expect("enroll");
        assert!(super::run_ingress_retirement_sweep(&state).await);
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&stream)
            .await
            .expect("persisted stream protected")
            .is_some());
        persistence
            .delete_session(&stream)
            .await
            .expect("terminal durable cleanup");
        assert!(super::run_ingress_retirement_sweep(&state).await);
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&stream)
            .await
            .expect("retired stream")
            .is_none());
    }

    #[tokio::test]
    async fn orphan_scan_preserves_live_enrollment_then_retires_released_claim() {
        let state = create_test_websocket_state().await;
        let stream = waddle_xmpp::pending_delivery::SmSessionId::new("orphan-enrollment");
        let registry = &state.deps.protocol.sm_session_registry;
        let publication = registry
            .ensure_session_claim(stream.as_str())
            .await
            .expect("acquire enable claim");
        state
            .deps
            .protocol
            .ingress
            .enroll_stream(&stream)
            .await
            .expect("enroll");
        assert!(super::run_ingress_retirement_sweep(&state).await);
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&stream)
            .await
            .expect("live stream")
            .is_some());
        drop(publication);
        assert!(registry.defer_unpublished_enabled_claim_release(stream.as_str()));
        assert!(super::run_ingress_retirement_sweep(&state).await);
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&stream)
            .await
            .expect("claim release pending")
            .is_some());
        registry.retry_pending_claim_releases(64).await;
        assert!(super::run_ingress_retirement_sweep(&state).await);
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&stream)
            .await
            .expect("retired stream")
            .is_none());
    }

    #[tokio::test]
    async fn orphan_scan_retries_failed_retirement_from_durable_stream_row() {
        let state = create_test_websocket_state().await;
        let stream = waddle_xmpp::pending_delivery::SmSessionId::new("retirement-retry");
        state
            .deps
            .protocol
            .ingress
            .enroll_stream(&stream)
            .await
            .expect("enroll");
        let db = state.deps.app_state.db_pool.global();
        db.execute("CREATE TRIGGER block_ingress_retirement BEFORE DELETE ON ingress_sm_streams BEGIN SELECT RAISE(ABORT, 'retirement test failure'); END").await.expect("block retirement");
        assert!(!super::run_ingress_retirement_sweep(&state).await);
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&stream)
            .await
            .expect("retained retry row")
            .is_some());
        db.execute("DROP TRIGGER block_ingress_retirement")
            .await
            .expect("unblock retirement");
        assert!(super::run_ingress_retirement_sweep(&state).await);
        assert!(state
            .deps
            .protocol
            .ingress
            .lookup_stream(&stream)
            .await
            .expect("retired on retry")
            .is_none());
    }

    #[tokio::test]
    async fn sm_expiry_generation_keeps_a_same_full_jid_replacement_occupancy() {
        let state = create_test_websocket_state().await;
        let room_jid = room("sm-expiry-replacement");
        let jid = full_jid("alice@example.com/web");
        let first_generation = OccupancySessionGeneration::mint();
        let second_generation = OccupancySessionGeneration::mint();

        join_member_with_generation(state.as_ref(), &room_jid, &jid, "alice", first_generation)
            .await;
        let (tx, _rx) = mpsc::channel(4);
        register_test_connection(state.as_ref(), &jid, tx).await;
        join_member_with_generation(state.as_ref(), &room_jid, &jid, "alice", second_generation)
            .await;

        state
            .deps
            .protocol
            .sm_session_registry
            .store_session(expired_detached_session(
                "expired-g1",
                jid.clone(),
                first_generation,
            ))
            .await
            .expect("store detached session");

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        run_sm_expiry_sweep(&state).await;

        let snapshot = snapshot_room(state.as_ref(), &room_jid).await;
        assert!(
            snapshot.room.find_occupant_by_real_jid(&jid).is_some(),
            "the replacement occupant must remain after expiring the detached g1 session"
        );
        assert!(
            state.deps.protocol.connection_registry.is_connected(&jid),
            "the replacement connection must remain registered"
        );
    }
}

#[cfg(test)]
async fn assert_room_registry_death_is_critical(state: Arc<WebSocketState>) {
    let process_stop = state.deps.shutdown.stop_token();
    spawn_critical_registry_supervisor(&state).await;
    state.deps.protocol.room_registry.kill();
    state.deps.protocol.room_registry.wait_for_shutdown().await;
    tokio::task::yield_now().await;

    assert_eq!(
        state.deps.app_state.node_lifecycle.critical_failure(),
        Some(crate::node_lifecycle::CriticalNodeFailure::RoomRegistryTerminated)
    );
    assert!(process_stop.is_cancelled());
    assert!(state.deps.app_state.node_lifecycle.admit().is_err());
}

#[cfg(test)]
async fn assert_user_registry_death_is_critical(state: Arc<WebSocketState>) {
    let process_stop = state.deps.shutdown.stop_token();
    spawn_critical_registry_supervisor(&state).await;
    state.deps.protocol.user_registry.kill();
    state.deps.protocol.user_registry.wait_for_shutdown().await;
    tokio::task::yield_now().await;

    assert_eq!(
        state.deps.app_state.node_lifecycle.critical_failure(),
        Some(crate::node_lifecycle::CriticalNodeFailure::UserRegistryTerminated)
    );
    assert!(process_stop.is_cancelled());
    assert!(state.deps.app_state.node_lifecycle.admit().is_err());
}

#[cfg(test)]
async fn assert_ordinary_shutdown_is_not_critical(state: Arc<WebSocketState>) {
    let process_stop = state.deps.shutdown.stop_token();
    spawn_critical_registry_supervisor(&state).await;
    process_stop.cancel();
    tokio::task::yield_now().await;

    assert_eq!(state.deps.app_state.node_lifecycle.critical_failure(), None);
}

#[cfg(test)]
#[tokio::test]
async fn single_node_room_registry_death_is_critical() {
    assert_room_registry_death_is_critical(
        crate::server::routes::websocket::tests::create_test_websocket_state().await,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn single_node_user_registry_death_is_critical() {
    assert_user_registry_death_is_critical(
        crate::server::routes::websocket::tests::create_test_websocket_state().await,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn single_node_ordinary_shutdown_is_not_critical() {
    assert_ordinary_shutdown_is_not_critical(
        crate::server::routes::websocket::tests::create_test_websocket_state().await,
    )
    .await;
}

#[cfg(test)]
#[tokio::test]
async fn already_dead_room_registry_blocks_startup_promotion() {
    let state = crate::server::routes::websocket::tests::create_test_websocket_state().await;
    let lifecycle = crate::node_lifecycle::NodeLifecycle::starting();
    let stop = tokio_util::sync::CancellationToken::new();
    state.deps.protocol.room_registry.kill();
    state.deps.protocol.room_registry.wait_for_shutdown().await;

    let outcome = spawn_room_registry_lifetime_watch(
        state.deps.protocol.room_registry.clone(),
        lifecycle.clone(),
        stop.clone(),
    )
    .await
    .expect("room watcher arm outcome");

    assert_eq!(
        outcome,
        CriticalRegistryArm::Failed(
            crate::node_lifecycle::CriticalNodeFailure::RoomRegistryTerminated
        )
    );
    assert!(stop.is_cancelled());
    assert!(matches!(
        lifecycle.finish_startup(),
        crate::node_lifecycle::StartupServingTransition::Blocked(
            crate::node_lifecycle::NodeAdmission::Failed(
                crate::node_lifecycle::CriticalNodeFailure::RoomRegistryTerminated
            )
        )
    ));
}

#[cfg(test)]
#[tokio::test]
async fn already_dead_user_registry_blocks_startup_promotion() {
    let state = crate::server::routes::websocket::tests::create_test_websocket_state().await;
    let lifecycle = crate::node_lifecycle::NodeLifecycle::starting();
    let stop = tokio_util::sync::CancellationToken::new();
    state.deps.protocol.user_registry.kill();
    state.deps.protocol.user_registry.wait_for_shutdown().await;

    let outcome = spawn_user_registry_lifetime_watch(
        state.deps.protocol.user_registry.clone(),
        lifecycle.clone(),
        stop.clone(),
    )
    .await
    .expect("user watcher arm outcome");

    assert_eq!(
        outcome,
        CriticalRegistryArm::Failed(
            crate::node_lifecycle::CriticalNodeFailure::UserRegistryTerminated
        )
    );
    assert!(stop.is_cancelled());
    assert!(matches!(
        lifecycle.finish_startup(),
        crate::node_lifecycle::StartupServingTransition::Blocked(
            crate::node_lifecycle::NodeAdmission::Failed(
                crate::node_lifecycle::CriticalNodeFailure::UserRegistryTerminated
            )
        )
    ));
}

#[cfg(test)]
mod pending_delivery_retention_tests {
    use super::{run_pending_delivery_claim_sweep, run_pending_promotion_receipt_sweep};
    use crate::pending_delivery::DatabasePendingDeliveryStorage;
    use crate::server::routes::websocket::tests::create_test_websocket_state_with_sm_registry_and_pending_storage;
    use std::sync::Arc;
    use waddle_xmpp::pending_delivery::{
        InsertOutcome, PendingPayload, PendingRow, PendingRowId, QuotaPolicy, SmSessionId,
    };
    use waddle_xmpp::stream_management::persistence::{
        InMemorySmPersistence, PersistedSession, SmPersistenceStorage,
    };
    use waddle_xmpp::stream_management::InMemorySmSessionRegistry;

    use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;

    fn pending_row() -> PendingRow {
        let recipient: jid::BareJid = "offline@example.com".parse().expect("recipient");
        let mut message = xmpp_parsers::message::Message::new(Some(recipient.clone().into()));
        message.from = Some("sender@example.com/web".parse().expect("sender"));
        message.bodies.insert(
            xmpp_parsers::message::Lang::new(),
            "pending message".to_owned(),
        );
        PendingRow {
            id: PendingRowId::fresh(),
            recipient,
            original_receipt_at: chrono::Utc::now(),
            payload: PendingPayload::Transient(Box::new(message)),
            flushed_in_session: None,
            outbound_sequence: None,
        }
    }

    #[tokio::test]
    async fn real_pending_claim_janitor_ages_out_rows_restores_quota_and_exports_metric() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let storage = Arc::new(
            DatabasePendingDeliveryStorage::open(None, QuotaPolicy::CountCap { max_rows: 1 })
                .await
                .expect("database pending storage"),
        );
        let state = create_test_websocket_state_with_sm_registry_and_pending_storage(
            Arc::new(InMemorySmSessionRegistry::new()),
            storage.clone(),
        )
        .await;
        let mut expired = pending_row();
        expired.original_receipt_at -= chrono::Duration::days(366);
        assert_eq!(
            storage.insert(expired).await.expect("old row"),
            InsertOutcome::Inserted
        );
        let new_row = pending_row();
        assert_eq!(
            storage.insert(new_row.clone()).await.expect("full quota"),
            InsertOutcome::QuotaExceeded
        );

        let mut recovery = crate::pending_delivery::PendingRecovery::default();
        run_pending_delivery_claim_sweep(&state, 60, &mut recovery).await;

        assert_eq!(
            metrics.counter_sum("xmpp.pending_delivery.aged_out", &[]),
            Some(1)
        );
        assert_eq!(
            storage
                .insert(new_row.clone())
                .await
                .expect("capacity after real sweep"),
            InsertOutcome::Inserted
        );
        let retained = storage.list(&new_row.recipient).await.expect("new queue");
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].id, new_row.id);
        assert_eq!(
            metrics.counter_sum(
                "waddle.janitor.sweeps",
                &[
                    ("janitor", "pending_delivery_claim"),
                    ("outcome", "completed")
                ]
            ),
            Some(1)
        );
    }

    fn live_source(stream_id: &str) -> PersistedSession {
        PersistedSession {
            stream_id: SmSessionId::new(stream_id),
            user_id: "offline@example.com".to_owned(),
            jid: "offline@example.com/web".parse().expect("source JID"),
            occupancy_session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
            inbound_count: 0,
            outbound_count: 1,
            last_acked: 0,
            replay_gap_through: None,
            max_resume_time: Some(0),
            detached_at: chrono::Utc::now(),
            max_resume_duration: std::time::Duration::ZERO,
            carbons_enabled: false,
            roster_interested: false,
            blocklist_interested: false,
            presence_available: false,
            presence_show: None,
            presence_status: None,
            presence_priority: 0,
            presence_payloads: Vec::new(),
        }
    }

    #[tokio::test]
    async fn orphan_claim_sweep_protects_durable_sm_custody_before_and_after_resume_ack() {
        use waddle_xmpp::ownership::{ClaimEpoch, NodeIdentity};
        use waddle_xmpp::stream_management::persistence::{SmAckWindow, SmClaimFence};
        let pending = Arc::new(
            DatabasePendingDeliveryStorage::open(None, QuotaPolicy::Unlimited)
                .await
                .expect("pending database"),
        );
        let row = pending_row();
        let recipient = row.recipient.clone();
        let stream = SmSessionId::new("restart-with-unsettled-resume-ack");
        pending.insert(row).await.expect("pending row");
        let claimed = pending
            .claim_for_session(&recipient, &stream)
            .await
            .expect("claim");
        pending
            .record_pushed_at(&claimed[0].id, 1)
            .await
            .expect("offered sequence");
        let source = Arc::new(InMemorySmPersistence::new());
        source
            .upsert_session(live_source(stream.as_str()))
            .await
            .expect("source");
        let fence = SmClaimFence::new(
            NodeIdentity::new("test-node", "test-incarnation"),
            ClaimEpoch(1),
        );
        // Simulate a restart before this source has been rehydrated locally.
        let registry = Arc::new(InMemorySmSessionRegistry::new().with_persistence(source.clone()));
        assert!(registry.live_session_ids().expect("local IDs").is_empty());
        let state = create_test_websocket_state_with_sm_registry_and_pending_storage(
            registry,
            pending.clone(),
        )
        .await;
        let mut recovery = crate::pending_delivery::PendingRecovery::default();
        run_pending_delivery_claim_sweep(&state, 0, &mut recovery).await;
        let retained = pending
            .list(&recipient)
            .await
            .expect("retained pending row");
        assert_eq!(retained[0].flushed_in_session, Some(stream.clone()));
        assert_eq!(retained[0].outbound_sequence, Some(1));
        source
            .acknowledge_claimed_session(&stream, 1, &fence, None)
            .await
            .expect("durable ACK");
        run_pending_delivery_claim_sweep(&state, 0, &mut recovery).await;
        let retained = pending
            .list(&recipient)
            .await
            .expect("ACK remains protected");
        assert_eq!(retained[0].flushed_in_session, Some(stream.clone()));
        // Remove only the protection in this control: it proves claim age and
        // the ordinary orphan predicate would otherwise release this row.
        source
            .confirm_acknowledgement(
                &stream,
                SmAckWindow {
                    from_exclusive: 0,
                    to_inclusive: 1,
                },
                &fence,
                None,
            )
            .await
            .expect("clear control protection");
        source
            .delete_session(&stream)
            .await
            .expect("retire control source");
        run_pending_delivery_claim_sweep(&state, 0, &mut recovery).await;
        let released = pending
            .list(&recipient)
            .await
            .expect("ordinary orphan release");
        assert!(released[0].flushed_in_session.is_none());
        assert!(released[0].outbound_sequence.is_none());
    }

    #[tokio::test]
    async fn orphan_receipt_scan_advances_past_a_full_page_of_live_sources() {
        let storage = Arc::new(
            DatabasePendingDeliveryStorage::open(None, QuotaPolicy::Unlimited)
                .await
                .expect("receipt database"),
        );
        let sources = Arc::new(InMemorySmPersistence::new());
        let registry = Arc::new(InMemorySmSessionRegistry::new().with_persistence(sources.clone()));
        let state = create_test_websocket_state_with_sm_registry_and_pending_storage(
            registry,
            storage.clone(),
        )
        .await;
        for index in 0..129 {
            let source = format!("source-{index:03}");
            if index < 128 {
                sources
                    .upsert_session(live_source(&source))
                    .await
                    .expect("live canonical source");
            }
            assert_eq!(
                storage
                    .insert_fenced_and_prune_unacked(pending_row(), &source, 1)
                    .await
                    .expect("portable receipt"),
                InsertOutcome::Inserted
            );
        }
        let mut cursor = None;
        assert!(!run_pending_promotion_receipt_sweep(&state, i64::MAX, &mut cursor).await);
        assert_eq!(cursor.as_ref().map(SmSessionId::as_str), Some("source-127"));
        assert_eq!(
            storage
                .promotion_receipt_sources_before(i64::MAX, None, 200)
                .await
                .expect("receipts retained")
                .len(),
            129
        );

        assert!(!run_pending_promotion_receipt_sweep(&state, i64::MAX, &mut cursor).await);
        assert!(cursor.is_none(), "short final page wraps the next tick");
        let remaining = storage
            .promotion_receipt_sources_before(i64::MAX, None, 200)
            .await
            .expect("verified receipt cleanup");
        assert_eq!(
            remaining.len(),
            128,
            "live sources survive while the later orphan is retired"
        );
        assert!(!remaining.contains(&SmSessionId::new("source-128")));
        assert_eq!(
            storage
                .count(&pending_row().recipient)
                .await
                .expect("pending custody"),
            129,
            "receipt GC does not delete delivered-custody rows"
        );
    }
}

#[cfg(test)]
mod room_dormancy_tests {
    use super::{run_room_dormancy_sweep, sweep_dormant_rooms_once};
    use crate::server::routes::websocket::tests::create_test_websocket_state;
    use waddle_xmpp::muc::room_actor::{
        ChangeAffiliation, GetOccupantByJid, Join, JoinAffiliationGrant, JoinWithAffiliation,
        LeaveByRealJid,
    };
    use waddle_xmpp::muc::room_registry_actor::{CreateRoom, GetOrCreateRoom, RoomCount};
    use waddle_xmpp::muc::RoomConfig;
    use waddle_xmpp_core::{Affiliation, Role};

    fn full_jid(s: &str) -> jid::FullJid {
        s.parse().expect("valid full jid")
    }
    fn room_bare_jid(local: &str) -> jid::BareJid {
        format!("{local}@muc.example.com")
            .parse()
            .expect("bare jid")
    }

    #[tokio::test]
    async fn zero_work_room_dormancy_sweep_records_completed_heartbeat() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state().await;
        run_room_dormancy_sweep(&state).await;

        assert_eq!(
            metrics.counter_sum(
                "waddle.janitor.sweeps",
                &[("janitor", "room_dormancy"), ("outcome", "completed")],
            ),
            Some(1),
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn room_dormancy_sweep_records_the_janitor_span() {
        let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let spans = waddle_xmpp::telemetry::test_support::acquire_spans();
        let state = create_test_websocket_state().await;

        run_room_dormancy_sweep(&state).await;

        assert_eq!(
            spans.recorded_field("janitor.sweep", "janitor").as_deref(),
            Some("room_dormancy"),
        );
    }

    /// #1483: `parent: None` is the load-bearing property — a sweep span
    /// that inherited an active local span could be dropped along with it
    /// by the #1438 sampler. Pin that the production constructor starts a
    /// fresh root even when a span is active.
    #[tokio::test(flavor = "current_thread")]
    async fn janitor_sweep_span_is_a_root_even_inside_an_active_span() {
        let spans = waddle_xmpp::telemetry::test_support::acquire_spans();
        let outer = tracing::info_span!("actor.handle_message");
        let sweep = outer.in_scope(|| super::janitor_sweep_span(super::Janitor::RoomDormancy));
        drop(sweep);
        drop(outer);

        let exported = spans.exported();
        let sweep = exported
            .iter()
            .find(|span| span.name == "janitor.sweep")
            .expect("sweep span must export");
        assert_eq!(
            sweep.parent_span_id,
            opentelemetry::trace::SpanId::INVALID,
            "the sweep span must root a fresh trace, not inherit the \
             active span as its parent"
        );
    }

    #[tokio::test]
    async fn sweep_evicts_dormant_persistent_rooms() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("dormant");
        state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create");

        let before: usize = state
            .deps
            .protocol
            .room_registry
            .ask(RoomCount)
            .await
            .expect("count");
        assert_eq!(before, 1);

        let counts = sweep_dormant_rooms_once(&state).await;
        assert_eq!(counts.examined, 1);
        assert_eq!(counts.evicted, 1);
        assert_eq!(counts.remaining, 0);
    }

    #[tokio::test]
    async fn sweep_skips_room_with_occupant() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("busy");
        let actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create");
        actor
            .ask(Join {
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                nick: "alice".to_string(),
                real_jid: full_jid("alice@example.com/r1"),
                role: Role::Participant,
                affiliation: Affiliation::Member,
            })
            .await
            .expect("join");

        let counts = sweep_dormant_rooms_once(&state).await;
        assert_eq!(counts.examined, 1);
        assert_eq!(counts.evicted, 0);
        assert_eq!(counts.remaining, 1);
    }

    #[tokio::test]
    async fn sweep_skips_room_with_affiliation_grant() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("graced");
        let actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create");
        actor
            .ask(ChangeAffiliation {
                jid: "alice@example.com".parse().expect("bare jid"),
                affiliation: Affiliation::Admin,
            })
            .await
            .expect("change affiliation");

        let counts = sweep_dormant_rooms_once(&state).await;
        assert_eq!(counts.evicted, 0);
        assert_eq!(counts.remaining, 1);
    }

    #[tokio::test]
    async fn sweep_evicts_room_after_last_occupant_leaves() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("emptied");
        let actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create");
        let alice = full_jid("alice@example.com/r1");
        actor
            .ask(Join {
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                nick: "alice".to_string(),
                real_jid: alice.clone(),
                role: Role::Participant,
                affiliation: Affiliation::Member,
            })
            .await
            .expect("join");
        let waddle_xmpp::muc::room_actor::LeaveDisposition::Left(outcome) = actor
            .ask(LeaveByRealJid {
                sender_jid: alice,
                cause: waddle_xmpp::muc::durable::OccupancyLeaveCause::Disconnect,
                session: waddle_xmpp::muc::room_actor::LeaveSessionSelector::Any,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            })
            .await
            .expect("leave")
        else {
            panic!("occupant leaves");
        };
        // #1647: acknowledge the departure receipt — an unacknowledged
        // receipt now legitimately vetoes dormancy/eviction.
        assert_eq!(
            actor
                .ask(waddle_xmpp::muc::room_actor::AckDepartureReceipt {
                    attempt: outcome.acknowledge,
                })
                .await
                .expect("ack ask"),
            waddle_xmpp::muc::room_actor::AckDepartureOutcome::Acknowledged
        );

        let counts = sweep_dormant_rooms_once(&state).await;
        assert_eq!(counts.evicted, 1);
        assert_eq!(counts.remaining, 0);
    }

    /// #1110: a resolver-derived member affiliation (written by every
    /// managed-channel join) must NOT pin the room in the registry —
    /// once the last member leaves, the sweep evicts the room. Before
    /// the fix this leaked one room actor per ever-visited channel.
    #[tokio::test]
    async fn sweep_evicts_room_with_only_resolver_derived_affiliation() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("resolver-graced");
        let actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create");
        let alice = full_jid("alice@example.com/r1");
        actor
            .ask(JoinWithAffiliation {
                joiner_domain: waddle_xmpp::muc::room_actor::JoinerDomain::Unresolved,
                sender_jid: alice.clone(),
                nick: "alice".to_string(),
                affiliation_grant: JoinAffiliationGrant::Resolver(Affiliation::Member),
                local_domain: "example.com".to_string(),
                admission_revision: 0,
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
            })
            .await
            .expect("resolver-derived member join");
        let waddle_xmpp::muc::room_actor::LeaveDisposition::Left(outcome) = actor
            .ask(LeaveByRealJid {
                sender_jid: alice,
                cause: waddle_xmpp::muc::durable::OccupancyLeaveCause::Disconnect,
                session: waddle_xmpp::muc::room_actor::LeaveSessionSelector::Any,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            })
            .await
            .expect("leave")
        else {
            panic!("occupant leaves");
        };
        // #1647: acknowledge the departure receipt — an unacknowledged
        // receipt now legitimately vetoes dormancy/eviction.
        assert_eq!(
            actor
                .ask(waddle_xmpp::muc::room_actor::AckDepartureReceipt {
                    attempt: outcome.acknowledge,
                })
                .await
                .expect("ack ask"),
            waddle_xmpp::muc::room_actor::AckDepartureOutcome::Acknowledged
        );

        let counts = sweep_dormant_rooms_once(&state).await;
        assert_eq!(
            counts.evicted, 1,
            "resolver-derived affiliations are re-derived on the next \
             join and must not block dormancy eviction (#1110)"
        );
        assert_eq!(counts.remaining, 0);
    }

    /// #1110: eviction of a resolver-affiliated room is lossless — a
    /// rejoin re-spawns the room through the registry and the resolver
    /// re-applies the member affiliation.
    #[tokio::test]
    async fn rejoin_after_dormancy_eviction_re_resolves_affiliation() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("re-resolved");
        let actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create");
        let alice = full_jid("alice@example.com/r1");
        actor
            .ask(JoinWithAffiliation {
                joiner_domain: waddle_xmpp::muc::room_actor::JoinerDomain::Unresolved,
                sender_jid: alice.clone(),
                nick: "alice".to_string(),
                affiliation_grant: JoinAffiliationGrant::Resolver(Affiliation::Member),
                local_domain: "example.com".to_string(),
                admission_revision: 0,
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
            })
            .await
            .expect("first join");
        let waddle_xmpp::muc::room_actor::LeaveDisposition::Left(outcome) = actor
            .ask(LeaveByRealJid {
                sender_jid: alice.clone(),
                cause: waddle_xmpp::muc::durable::OccupancyLeaveCause::Disconnect,
                session: waddle_xmpp::muc::room_actor::LeaveSessionSelector::Any,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            })
            .await
            .expect("leave")
        else {
            panic!("occupant leaves");
        };
        // #1647: acknowledge the departure receipt — an unacknowledged
        // receipt now legitimately vetoes dormancy/eviction.
        assert_eq!(
            actor
                .ask(waddle_xmpp::muc::room_actor::AckDepartureReceipt {
                    attempt: outcome.acknowledge,
                })
                .await
                .expect("ack ask"),
            waddle_xmpp::muc::room_actor::AckDepartureOutcome::Acknowledged
        );
        let counts = sweep_dormant_rooms_once(&state).await;
        assert_eq!(counts.evicted, 1, "room evicted while dormant");

        // Rejoin: the registry re-spawns a fresh actor and the join
        // path re-applies the resolver-derived affiliation.
        let respawned = state
            .deps
            .protocol
            .room_registry
            .ask(GetOrCreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("respawn room")
            .actor_ref;
        respawned
            .ask(JoinWithAffiliation {
                joiner_domain: waddle_xmpp::muc::room_actor::JoinerDomain::Unresolved,
                sender_jid: alice.clone(),
                nick: "alice".to_string(),
                affiliation_grant: JoinAffiliationGrant::Resolver(Affiliation::Member),
                local_domain: "example.com".to_string(),
                admission_revision: 0,
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
            })
            .await
            .expect("rejoin after eviction");
        let occupant = respawned
            .ask(GetOccupantByJid { jid: alice })
            .await
            .expect("occupant lookup")
            .expect("alice is an occupant again");
        assert_eq!(
            occupant.affiliation,
            Affiliation::Member,
            "the resolver-derived member affiliation is re-applied on rejoin"
        );
    }
}

#[cfg(test)]
mod user_reaper_tests {
    use super::{run_user_actor_reaper_sweep, sweep_empty_user_actors_once};
    use crate::server::routes::websocket::tests::create_test_websocket_state;
    use std::sync::Arc;
    use waddle_xmpp::registry::{
        ConnectionEntry, GetUser, RegisterUserResource, TrySendPeer, UserCount,
        WireUserClusteringClaims,
    };

    fn full_jid(s: &str) -> jid::FullJid {
        s.parse().expect("valid full jid")
    }

    fn sample_stanza(to: &jid::FullJid) -> waddle_xmpp::Stanza {
        let mut msg = xmpp_parsers::message::Message::new(Some(jid::Jid::from(to.clone())));
        msg.type_ = xmpp_parsers::message::MessageType::Chat;
        msg.bodies
            .insert(xmpp_parsers::message::Lang::new(), "hi".to_string());
        waddle_xmpp::Stanza::Message(msg)
    }

    struct HoldReaperUser {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl kameo::message::Message<HoldReaperUser> for waddle_xmpp::registry::user_actor::UserActor {
        type Reply = ();

        async fn handle(
            &mut self,
            msg: HoldReaperUser,
            _ctx: &mut kameo::message::Context<Self, Self::Reply>,
        ) {
            msg.entered.notify_one();
            msg.release.notified().await;
        }
    }

    #[tokio::test]
    async fn busy_user_unregister_is_deferred_without_failed_heartbeat() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state().await;
        let registry = &state.deps.protocol.user_registry;
        let jid = full_jid("busy-reaper@example.com/web");
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        registry
            .ask(RegisterUserResource {
                jid: jid.clone(),
                entry: ConnectionEntry::new(tx),
            })
            .await
            .expect("register resource awaiting cleanup");
        let actor = registry
            .ask(GetUser {
                bare_jid: jid.to_bare(),
            })
            .await
            .expect("look up registered user")
            .expect("registered actor exists");
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        actor
            .tell(HoldReaperUser {
                entered: entered.clone(),
                release: release.clone(),
            })
            .await
            .expect("hold user actor busy");
        entered.notified().await;
        registry
            .ask(waddle_xmpp::registry::RecordPendingUserUnregister {
                jid: jid.clone(),
                owner: None,
            })
            .await
            .expect("record owed resource cleanup");

        // Database setup needs real time; only the gated actor retry is virtual.
        tokio::time::pause();
        run_user_actor_reaper_sweep(&state).await;
        assert_eq!(
            metrics.counter_sum(
                "waddle.janitor.sweeps",
                &[("janitor", "user_actor_reaper"), ("outcome", "deferred"),]
            ),
            Some(1),
            "busy child actors defer work without failing the reaper"
        );
        assert_eq!(
            metrics.counter_sum(
                "waddle.janitor.sweeps",
                &[("janitor", "user_actor_reaper"), ("outcome", "failed"),]
            ),
            Some(0)
        );

        release.notify_one();
        actor
            .ask(waddle_xmpp::registry::user_actor::ResourceCount)
            .await
            .expect("drain prior child asks after releasing the gate");
        let recovered = sweep_empty_user_actors_once(&state).await;
        assert_eq!(recovered.outcome(), super::SweepOutcome::Completed);
        assert_eq!(recovered.remaining, 0);
    }

    pub(super) struct CountingReleaseFailureClaimStore {
        pub(super) inner: waddle_xmpp::ownership::InProcessClaimStore,
        pub(super) fail_release: std::sync::atomic::AtomicBool,
        pub(super) release_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl waddle_xmpp::ownership::ClaimStore for CountingReleaseFailureClaimStore {
        async fn ensure_schema(&self) -> Result<(), waddle_xmpp::ownership::ClaimError> {
            self.inner.ensure_schema().await
        }

        async fn acquire(
            &self,
            entity: &waddle_xmpp::ownership::Entity,
            me: &waddle_xmpp::ownership::NodeIdentity,
        ) -> Result<waddle_xmpp::ownership::ClaimEpoch, waddle_xmpp::ownership::ClaimError>
        {
            self.inner.acquire(entity, me).await
        }

        async fn ensure_claimed(
            &self,
            entity: &waddle_xmpp::ownership::Entity,
            me: &waddle_xmpp::ownership::NodeIdentity,
        ) -> Result<waddle_xmpp::ownership::ClaimEpoch, waddle_xmpp::ownership::ClaimError>
        {
            self.inner.ensure_claimed(entity, me).await
        }

        async fn steal_stale(
            &self,
            entity: &waddle_xmpp::ownership::Entity,
            observed: waddle_xmpp::ownership::ClaimEpoch,
            staleness: waddle_xmpp::ownership::StalePredicate,
            me: &waddle_xmpp::ownership::NodeIdentity,
        ) -> Result<waddle_xmpp::ownership::ClaimEpoch, waddle_xmpp::ownership::ClaimError>
        {
            self.inner
                .steal_stale(entity, observed, staleness, me)
                .await
        }

        async fn steal_for_resume(
            &self,
            entity: &waddle_xmpp::ownership::Entity,
            observed: waddle_xmpp::ownership::ClaimEpoch,
            witness: waddle_xmpp::ownership::ResumeIdentityProof,
            me: &waddle_xmpp::ownership::NodeIdentity,
        ) -> Result<waddle_xmpp::ownership::ClaimEpoch, waddle_xmpp::ownership::ClaimError>
        {
            self.inner
                .steal_for_resume(entity, observed, witness, me)
                .await
        }

        async fn current_claim(
            &self,
            entity: &waddle_xmpp::ownership::Entity,
        ) -> Result<Option<waddle_xmpp::ownership::ClaimSnapshot>, waddle_xmpp::ownership::ClaimError>
        {
            self.inner.current_claim(entity).await
        }

        async fn fence(
            &self,
            entity: &waddle_xmpp::ownership::Entity,
            me: &waddle_xmpp::ownership::NodeIdentity,
            mine: waddle_xmpp::ownership::ClaimEpoch,
        ) -> Result<bool, waddle_xmpp::ownership::ClaimError> {
            self.inner.fence(entity, me, mine).await
        }

        async fn release(
            &self,
            entity: &waddle_xmpp::ownership::Entity,
            me: &waddle_xmpp::ownership::NodeIdentity,
            mine: waddle_xmpp::ownership::ClaimEpoch,
        ) -> Result<(), waddle_xmpp::ownership::ClaimError> {
            self.release_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_release.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(waddle_xmpp::ownership::ClaimError::Backend(
                    "injected user-claim release failure".to_string(),
                ));
            }
            self.inner.release(entity, me, mine).await
        }

        async fn release_exact(
            &self,
            entity: &waddle_xmpp::ownership::Entity,
            me: &waddle_xmpp::ownership::NodeIdentity,
            mine: waddle_xmpp::ownership::ClaimEpoch,
        ) -> Result<waddle_xmpp::ownership::ExactReleaseOutcome, waddle_xmpp::ownership::ClaimError>
        {
            self.inner.release_exact(entity, me, mine).await
        }

        async fn release_many(
            &self,
            entities: &[waddle_xmpp::ownership::Entity],
            me: &waddle_xmpp::ownership::NodeIdentity,
        ) -> Result<(), waddle_xmpp::ownership::ClaimError> {
            self.inner.release_many(entities, me).await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn user_actor_reaper_sweep_records_the_janitor_span() {
        let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let spans = waddle_xmpp::telemetry::test_support::acquire_spans();
        let state = create_test_websocket_state().await;

        run_user_actor_reaper_sweep(&state).await;

        assert_eq!(
            spans.recorded_field("janitor.sweep", "janitor").as_deref(),
            Some("user_actor_reaper"),
        );
    }

    /// #1483 acceptance, production path: the registry asks a real sweep
    /// makes must export `actor.handle_message` spans parented under the
    /// exported `janitor.sweep` root — the property the sampler needs to
    /// keep sweep work traceable. This is the test that fails if the
    /// sweep body escapes the instrumented scope (e.g. a dropped
    /// `.instrument` or a wrapper around the wrong future).
    #[tokio::test(flavor = "current_thread")]
    async fn user_actor_reaper_actor_children_are_parented_under_the_sweep_root() {
        let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let spans = waddle_xmpp::telemetry::test_support::acquire_spans();
        let state = create_test_websocket_state().await;

        run_user_actor_reaper_sweep(&state).await;

        let exported = spans.exported();
        // Other janitors of the application (the account coordinator's
        // reaper) export their own `janitor.sweep` roots.
        let root = exported
            .iter()
            .find(|span| {
                span.name == "janitor.sweep"
                    && span.attributes.iter().any(|kv| {
                        kv.key.as_str() == "janitor" && kv.value.as_str() == "user_actor_reaper"
                    })
            })
            .expect("the sweep root must export once the sweep completes");
        assert!(
            exported
                .iter()
                .any(|span| span.name == "actor.handle_message"
                    && span.parent_span_id == root.span_context.span_id()),
            "the sweep's registry asks must export actor.handle_message \
             spans parented under the janitor.sweep root; exported: {:?}",
            exported
                .iter()
                .map(|span| span.name.as_ref())
                .collect::<Vec<&str>>()
        );
    }

    /// End-to-end sweep over the actor tree: register a resource, force the
    /// production closed-channel eviction so the actor is empty-but-registered,
    /// then assert the sweep reaps it, its accounting is correct, and the
    /// `waddle_user_actor_reaped_total` metric fires.
    #[tokio::test]
    async fn sweep_reaps_orphaned_empty_user_actor() {
        // Hold the metric-reader guard for the whole check: it serialises
        // against other metric-asserting tests and drains prior samples.
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;

        let state = create_test_websocket_state().await;
        let jid = full_jid("alice@example.com/web");
        let user_registry = &state.deps.protocol.user_registry;

        let (tx, rx) = tokio::sync::mpsc::channel(16);
        user_registry
            .ask(RegisterUserResource {
                jid: jid.clone(),
                entry: ConnectionEntry::new(tx),
            })
            .await
            .expect("register");

        // Close the channel and drive one delivery so try_deliver evicts the
        // last resource — the actor is now empty but still registered.
        drop(rx);
        let actor = user_registry
            .ask(GetUser {
                bare_jid: jid.to_bare(),
            })
            .await
            .expect("get user")
            .expect("actor exists");
        actor
            .ask(TrySendPeer {
                ingress_append: None,
                jid: jid.clone(),
                stanza: sample_stanza(&jid),
                original_receipt_at: None,
            })
            .await
            .expect("try send");
        assert_eq!(user_registry.ask(UserCount).await.expect("count"), 1);

        let counts = sweep_empty_user_actors_once(&state).await;
        assert_eq!(counts.examined, 1);
        assert_eq!(counts.reaped, 1);
        assert_eq!(counts.remaining, 0);

        assert_eq!(
            metrics.counter_sum("xmpp.user_actor.reaped", &[]),
            Some(1),
            "the reaper must increment the reaped counter"
        );
    }

    /// A user with a live resource is examined but never reaped.
    #[tokio::test]
    async fn sweep_keeps_user_with_live_resource() {
        let state = create_test_websocket_state().await;
        let jid = full_jid("bob@example.com/web");
        let user_registry = &state.deps.protocol.user_registry;

        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        user_registry
            .ask(RegisterUserResource {
                jid: jid.clone(),
                entry: ConnectionEntry::new(tx),
            })
            .await
            .expect("register");

        let counts = sweep_empty_user_actors_once(&state).await;
        assert_eq!(counts.examined, 1);
        assert_eq!(counts.reaped, 0);
        assert_eq!(counts.remaining, 1);
    }

    #[tokio::test]
    async fn sweep_retries_terminal_claim_release_recorded_during_reap() {
        let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state().await;
        let jid = full_jid("carol@example.com/web");
        let user_registry = &state.deps.protocol.user_registry;
        let claim_store = Arc::new(CountingReleaseFailureClaimStore {
            inner: waddle_xmpp::ownership::InProcessClaimStore::new(),
            fail_release: std::sync::atomic::AtomicBool::new(true),
            release_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        user_registry
            .ask(WireUserClusteringClaims {
                claim_store: claim_store.clone(),
                node_identity: waddle_xmpp::ownership::SharedNodeIdentity::new(
                    waddle_xmpp::ownership::NodeIdentity::new("user-reaper-node", "test"),
                ),
            })
            .await
            .expect("wire custom claim store");

        let (tx, rx) = tokio::sync::mpsc::channel(16);
        user_registry
            .ask(RegisterUserResource {
                jid: jid.clone(),
                entry: ConnectionEntry::new(tx),
            })
            .await
            .expect("register");

        drop(rx);
        let actor = user_registry
            .ask(GetUser {
                bare_jid: jid.to_bare(),
            })
            .await
            .expect("get user")
            .expect("actor exists");
        actor
            .ask(TrySendPeer {
                ingress_append: None,
                jid: jid.clone(),
                stanza: sample_stanza(&jid),
                original_receipt_at: None,
            })
            .await
            .expect("try send");

        let counts = sweep_empty_user_actors_once(&state).await;
        assert_eq!(counts.examined, 1);
        assert_eq!(counts.reaped, 1);
        assert_eq!(counts.remaining, 0);
        assert!(
            counts.failed,
            "a reap-time claim-release failure must keep the sweep non-complete"
        );
        assert_eq!(
            claim_store
                .release_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the janitor must retry terminal release work again after the reap loop"
        );

        claim_store
            .fail_release
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let retry_counts = sweep_empty_user_actors_once(&state).await;
        assert_eq!(retry_counts.reaped, 0);
        assert_eq!(retry_counts.remaining, 0);
        assert!(
            !retry_counts.failed,
            "once the release backend recovers, the next sweep should fully converge"
        );
        assert_eq!(
            claim_store
                .release_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            3,
            "the deferred terminal release should clear on the next sweep"
        );
    }
}

mod implementation;
#[cfg(test)]
use implementation::janitor_sweep_span;
pub(crate) use implementation::max_drain_duration_from_env;

pub(crate) use implementation::run_graceful_shutdown_drain;
pub(crate) use implementation::run_ingress_retirement_sweep;
pub(crate) use implementation::run_local_muc_departure_sweep;
pub(crate) use implementation::run_notification_outbox_sweep;
pub(crate) use implementation::run_pending_delivery_claim_sweep;
#[cfg(test)]
use implementation::run_pending_promotion_receipt_sweep;

#[cfg(test)]
use implementation::run_room_dormancy_sweep;
#[cfg(test)]
use implementation::run_sm_expiry_sweep_with_custody_cursor;
#[cfg(test)]
use implementation::run_sm_retries_with_budget;
#[cfg(test)]
use implementation::run_user_actor_reaper_sweep;
pub(crate) use implementation::spawn_auth_state_janitor;
pub(crate) use implementation::spawn_call_teardown_outbox_janitor;
pub(crate) use implementation::spawn_critical_registry_supervisor;
pub(crate) use implementation::spawn_destroy_completion_janitor;
pub(crate) use implementation::spawn_graceful_shutdown_drain;
pub(crate) use implementation::spawn_local_muc_departure_janitor;
pub(crate) use implementation::spawn_notification_outbox_janitor;
pub(crate) use implementation::spawn_pending_delivery_claim_janitor;
pub(crate) use implementation::spawn_push_service_publish_job_janitor;
pub(crate) use implementation::spawn_room_dormancy_janitor;
pub(crate) use implementation::spawn_room_effect_outbox_janitor;
#[cfg(test)]
use implementation::spawn_room_registry_lifetime_watch;
pub(crate) use implementation::spawn_sm_expiry_janitor;
pub(crate) use implementation::spawn_user_actor_reaper;
#[cfg(test)]
use implementation::spawn_user_registry_lifetime_watch;
pub(crate) use implementation::sweep_dormant_rooms_once;
pub(crate) use implementation::sweep_empty_user_actors_once;
#[cfg(test)]
use implementation::CriticalRegistryArm;
pub(crate) use implementation::DormancySweepCounts;

pub(crate) use implementation::UserReaperSweepCounts;

#[cfg(feature = "test-support")]
pub(crate) use implementation::{run_notification_outbox_loop, run_push_service_publish_job_loop};
