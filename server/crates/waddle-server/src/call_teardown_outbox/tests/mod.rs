use super::{
    drain, drain_due, retry_delay_ms, CallTeardownLastError, CallTeardownPersistenceSupervisor,
    CallTeardownProducingNode, CallTeardownRetryOutcome, CallTeardownRetryReason,
    CallTeardownStatus, ClaimToken, BASE_RETRY_DELAY_MS, FAILED_RETENTION_MS, MAX_ATTEMPTS,
    MAX_RETRY_DELAY_MS,
};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use jid::{BareJid, FullJid};
use waddle_sfu::{
    AdminCallSite, CallGeneration, CallId, Identity, ListedRoom, LiveKitAdmin, LiveParticipant,
    MediaCapabilities, ObservedCallSids, ParticipantSid, RoomOccupancy, RoomSid, SfuError,
    SfuService,
};
use waddle_xmpp::muc::room_actor::UpsertMujiPresence;
use waddle_xmpp::xep::xep0167::MediaKind;
use waddle_xmpp::xep::xep0272::{Creator, Muji, MujiContent};
use waddle_xmpp_core::OccupancySessionGeneration;

use super::{CallTeardownIntent, CallTeardownOutboxStore, TeardownTarget};
use crate::db::Database;
use crate::server::routes::websocket::get_room_actor;
use crate::server::routes::websocket::handlers::presence::handle_muc_join as handle_muc_join_real;
use crate::server::routes::websocket::tests::{
    create_test_server_owner_session, create_test_websocket_state_with_sfu, snapshot_room,
};
use waddle_xmpp::ownership::{NodeIdentity, SharedNodeIdentity};

async fn store(name: &str) -> CallTeardownOutboxStore {
    CallTeardownOutboxStore::try_new(Database::in_memory(name).await.unwrap())
        .await
        .unwrap()
}

async fn handle_muc_join_with_occupancy_session(
    state: &crate::server::routes::websocket::WebSocketState,
    domain: &str,
    room_jid: &BareJid,
    sender_jid: &FullJid,
    nick: &str,
    presence_show: Option<crate::notification_activity::NotificationPresenceShow>,
    connection: (OccupancySessionGeneration, Option<&crate::auth::Session>),
) -> Vec<String> {
    let (occupancy_session, authenticated_session) = connection;
    let responses = handle_muc_join_real(
        state,
        domain,
        room_jid,
        sender_jid,
        nick,
        presence_show,
        crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
            registry_owner: None,
            occupancy_session,
            authenticated_session,
        },
    )
    .await;
    crate::server::routes::websocket::tests::unlock_room_the_join_created(
        state, room_jid, &responses,
    )
    .await;
    responses
}

fn participant_intent() -> CallTeardownIntent {
    CallTeardownIntent {
        binding_id: None,
        call_id: CallId::try_new("alice@example.test:call-1").unwrap(),
        target: TeardownTarget::Participant {
            identity: FullJid::from_str("alice@example.test/device").unwrap(),
            participant_sid: Some(ParticipantSid::try_new("PA_test").unwrap()),
        },
        generation: Some(CallGeneration::try_from(1).unwrap()),
        occupant: None,
        unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
        room_sid: Some(RoomSid::try_new("RM_test").unwrap()),
        session: None,
    }
}

fn participant_intent_with_occupant() -> CallTeardownIntent {
    CallTeardownIntent {
        binding_id: None,
        occupant: Some(occupant_generation()),
        unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
        ..participant_intent()
    }
}

fn occupant_generation() -> OccupancySessionGeneration {
    OccupancySessionGeneration::mint()
}

#[derive(Default)]
struct RecordingAdmin {
    remove_calls: Mutex<Vec<(CallId, Identity)>>,
    remove_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    fail_remove: bool,
    occupancy: Mutex<RoomOccupancy>,
}

impl LiveKitAdmin for RecordingAdmin {
    fn list_rooms(
        &self,
        _site: AdminCallSite,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<ListedRoom>, SfuError>> + Send + '_>,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn remove_participant<'a>(
        &'a self,
        _site: AdminCallSite,
        room: &'a CallId,
        identity: &'a Identity,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SfuError>> + Send + 'a>>
    {
        Box::pin(async move {
            self.remove_calls
                .lock()
                .expect("recording lock")
                .push((room.clone(), identity.clone()));
            let remove_gate = self.remove_gate.lock().expect("recording lock").clone();
            if let Some(remove_gate) = remove_gate {
                let _permit = remove_gate
                    .acquire()
                    .await
                    .expect("remove gate remains open");
            }
            if self.fail_remove {
                Err(SfuError::InvalidCallId("simulated admin failure".into()))
            } else {
                Ok(())
            }
        })
    }

    fn delete_room<'a>(
        &'a self,
        _site: AdminCallSite,
        _room: &'a CallId,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SfuError>> + Send + 'a>>
    {
        Box::pin(async { Ok(()) })
    }

    fn update_participant<'a>(
        &'a self,
        _site: AdminCallSite,
        _room: &'a CallId,
        _identity: &'a Identity,
        _capabilities: MediaCapabilities,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SfuError>> + Send + 'a>>
    {
        Box::pin(async { Ok(()) })
    }

    fn room_publications<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Vec<waddle_sfu::ParticipantPublications>, SfuError>,
                > + Send
                + 'a,
        >,
    > {
        panic!("unexpected call publication listing")
    }

    fn mute_published_track<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
        _: &'a waddle_sfu::TrackSid,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<waddle_sfu::TrackMuteOutcome, SfuError>>
                + Send
                + 'a,
        >,
    > {
        panic!("unexpected track mute")
    }

    fn room_occupancy<'a>(
        &'a self,
        _site: AdminCallSite,
        _room: &'a CallId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<RoomOccupancy, SfuError>> + Send + 'a>,
    > {
        Box::pin(async { Ok(self.occupancy.lock().expect("recording lock").clone()) })
    }
}

fn fixture_config() -> waddle_sfu::SfuConfig {
    waddle_sfu::SfuConfig {
        api_key: waddle_sfu::ApiKey::new("APItestkey"),
        api_secret: waddle_sfu::ApiSecret::from_text("super-secret-secret-32-bytes-min")
            .expect("test API secret"),
        webhook_api_key: None,
        webhook_secret: waddle_sfu::ApiSecret::from_text("super-secret-secret-32-bytes-min")
            .expect("test webhook secret"),
        ws_url: waddle_sfu::WebsocketUrl::try_new("wss://livekit.test/".parse().expect("test URL"))
            .expect("test websocket URL"),
        turn_host: waddle_sfu::TurnHost::new("turn.test"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: waddle_sfu::TurnSharedSecret::from_text("turn-secret"),
        token_ttl: chrono::Duration::seconds(3_600),
        turn_ttl: chrono::Duration::seconds(3_600),
    }
}

async fn state_with_executor(
    sfu: Arc<waddle_sfu::LiveKitSfu>,
) -> Arc<crate::server::routes::websocket::WebSocketState> {
    let sfu_service: Arc<dyn SfuService> = sfu.clone();
    let mut state = create_test_websocket_state_with_sfu(sfu_service).await;
    Arc::get_mut(&mut state)
        .expect("test state has one strong reference")
        .deps
        .protocol
        .call_teardown_executor = Some(sfu.teardown_executor().into());
    state
}

mod displaced;
mod drain_basics;
mod ghost_clear;
mod muji;
mod queued_takeover_leave;
mod retention_fences;
mod session_fence;
mod store_queue;
