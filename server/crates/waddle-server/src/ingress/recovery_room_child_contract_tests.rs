//! Native PostgreSQL characterization of accepted sealed room children.
//! Single-node retirement does not authorize retirement after unknown clustered
//! occupancy or lifecycle loss. No clustered manifest activation is used here.
use super::departed::settle_non_delivery_effects;
use super::{
    append_count, commit_submission, pass, planned_room, state_for, store_detached, Case,
    StateEnvironment,
};
use crate::ingress::append_authority::{same_message_content, AppendAuthority};
use crate::ingress::effects::RoomExecutionPath;
use crate::ingress::maintenance::{MaintenanceCursor, MaintenanceOutcome};
use crate::ingress::room_canonical::occupant_copy_message;
use crate::ingress::room_manifest_replay;
use crate::ingress::test_support::IngressFixture;
use crate::ingress::xep0045_room_manifest_tests::room_submission;
use crate::ingress::{receipt_key, RecoveryEnvironment};
use crate::ingress_substrate::MessageEnvelope;
use crate::ingress_uow::{CanonicalMessageRepository, IngressUowError};
use crate::server::routes::interpret::SmIngressAppendContext;
use crate::server::routes::websocket::WebSocketState;
use crate::sm_persistence::DatabaseSmPersistence;
use jid::FullJid;
use std::sync::Arc;
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey};
use waddle_xmpp::muc::durable::{
    OccupancyLeaveCause, RoomCommittedCoordinates, RoomLifecycleId, RoomRevision,
};
use waddle_xmpp::muc::room_actor::{
    ConfigEffectPlan, GetSnapshot, Join, LeaveAttemptId, LeaveByRealJid, LeaveOrigin,
    LeaveSessionSelector, UpdateConfig,
};
use waddle_xmpp::muc::room_registry_actor::{
    CreateRoom, DestroyRoom, DestroyRoomOutcome, DestroyRoomReason, GetRoom,
};
use waddle_xmpp::stream_management::persistence::SmPersistenceStorage;
use waddle_xmpp::stream_management::SmSessionRegistry;
use waddle_xmpp::{Affiliation, Role, Stanza};
use waddle_xmpp_core::OccupancySessionGeneration;

async fn envelope(f: &IngressFixture, key: MessageKey) -> MessageEnvelope {
    let mut tx = f.uow.begin().await.expect("read accepted source");
    let source = CanonicalMessageRepository::load_envelope(&mut tx, key)
        .await
        .expect("envelope query")
        .expect("accepted source");
    assert!(source.room_manifest().is_some(), "production seal required");
    tx.commit().await.expect("read commit");
    source
}

async fn join(state: &WebSocketState, resource: &FullJid, nick: &str) {
    state
        .deps
        .protocol
        .room_registry
        .ask(GetRoom {
            room_jid: "recovery@muc.example.com".parse().expect("room"),
        })
        .await
        .expect("registry")
        .expect("room actor")
        .ask(Join {
            session: OccupancySessionGeneration::mint(),
            nick: nick.into(),
            real_jid: resource.clone(),
            role: Role::Participant,
            affiliation: Affiliation::Member,
        })
        .await
        .expect("join");
}

async fn leave(state: &WebSocketState, resource: &FullJid) {
    state
        .deps
        .protocol
        .room_registry
        .ask(GetRoom {
            room_jid: "recovery@muc.example.com".parse().expect("room"),
        })
        .await
        .expect("registry")
        .expect("room actor")
        .ask(LeaveByRealJid {
            sender_jid: resource.clone(),
            cause: OccupancyLeaveCause::Explicit,
            session: LeaveSessionSelector::Any,
            attempt: LeaveAttemptId::generate(),
            origin: LeaveOrigin::Fresh,
        })
        .await
        .expect("leave");
}

async fn recover_twice(f: &IngressFixture, state: Arc<WebSocketState>, key: MessageKey) {
    let env: Arc<dyn RecoveryEnvironment> = Arc::new(StateEnvironment(state));
    for _ in 0..2 {
        assert_eq!(
            pass(f, &env, &MaintenanceCursor::default()).await,
            MaintenanceOutcome::Complete
        );
        let mut tx = f.uow.begin().await.expect("inspect terminal");
        assert!(CanonicalMessageRepository::is_terminal(&mut tx, key)
            .await
            .expect("terminal query"));
        tx.commit().await.expect("inspection commit");
    }
}

async fn policy_reasons(f: &IngressFixture, key: MessageKey) -> Vec<(String, String)> {
    let connection = f.db.guard().await.expect("policy inspection");
    let mut rows = connection.query(
        "SELECT resource, policy_discard_reason FROM ingress_delivery_receipts WHERE message_key = ?::uuid AND policy_discard_reason IS NOT NULL ORDER BY resource",
        crate::db_params![key.to_storage().to_string()],
    ).await.expect("child resolutions");
    let mut reasons = Vec::new();
    while let Some(row) = rows.next().await.expect("resolution row") {
        reasons.push((row.get(0).expect("resource"), row.get(1).expect("reason")));
    }
    reasons
}
