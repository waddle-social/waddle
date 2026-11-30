//! XMPP over WebSocket (RFC 7395) — WebSocket-only C2S transport.
//!
//! Provides the single WebSocket XMPP endpoint on port 443.  Each accepted
//! connection runs through a typed [`ConnectionPhase`] lifecycle state machine
//! (Unauthenticated → Authenticated → Ready → Closing) with no TCP fallback
//! and no legacy dispatch paths.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use futures::{Sink, SinkExt, StreamExt};
use jid::{BareJid, FullJid};
use kameo::actor::ActorRef;
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use quick_xml::Writer;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};
use waddle_xmpp::auth::{parse_oauthbearer, OAuthBearerResult};
use waddle_xmpp::commands::CommandRegistry;
use waddle_xmpp::inbox::storage::InboxStorage;
use waddle_xmpp::mam::MamStorage;
use waddle_xmpp::muc::room_actor::{LeaveByRealJid, RoomActor};
use waddle_xmpp::muc::room_registry_actor::RoomRegistryActor;
use waddle_xmpp::muc::RoomConfig;
use waddle_xmpp::protocol::frame::{
    inject_client_ns_if_missing, InboundFrame, ParseError, MAX_FRAME_SIZE,
};
use waddle_xmpp::protocol::{
    Blocklist, ConnectionPhase, InboundEvent, OutboundEvent, ScramPendingState, StanzaDispatcher,
    XmppStateMachine,
};
use waddle_xmpp::registry::{ConnectionRegistry, DeliveryKind, OutboundStanza};
use waddle_xmpp::stream_management::{
    InMemorySmSessionRegistry, SmEnable, SmResume, SmStanza, StreamManagementState, SM_NS,
};
use waddle_xmpp::xep::xep0421::OccupantIdSecret;
use waddle_xmpp::Stanza;
use xmpp_parsers::minidom::Element;

use crate::server::routes::websocket::handlers::iq::errors::not_authorized_iq_error;

#[cfg(test)]
use waddle_extensions::ExtensionManager;

use super::auth::AuthState;
use crate::auth::{localpart_to_jid, NativeUserStore, Session};
use crate::server::AppState;
use waddle_xmpp::auth::ScramServer;
use waddle_xmpp::pubsub::PubSubStorage;

mod account_binding;
mod account_retirement;
mod batch_write;
mod call_signaling_telemetry;
#[cfg(feature = "test-support")]
mod characterization_seams;
mod cleanup;
mod connection;
mod drain_append;
mod frame;
pub(crate) use frame::handle_xmpp_frame_with_admission;
pub(crate) mod frame_backstop;
pub use frame_backstop::{spawn_decoupled_streaming_inference, StreamingInferenceSession};
pub(crate) mod interpret_loop;
pub(crate) mod link_preview_refs;
pub(crate) mod link_preview_telemetry;
mod local_departures;
pub(crate) mod muc_call_sfu;
pub(crate) mod muc_invites;
mod outbound;
mod parse_errors;
mod registration;
#[cfg(feature = "clustering")]
pub(crate) use registration::complete_bind_retirements;
#[cfg(feature = "clustering")]
mod remote_muc_retry;
pub(crate) mod replay;
mod resource_binding;
mod resume_replay;
pub(crate) mod s2s_accounts;
pub(crate) mod s2s_delivery;
pub(crate) mod s2s_push;
#[cfg(feature = "clustering")]
mod s2s_room_relay;
#[cfg(all(feature = "clustering", feature = "test-support"))]
pub(crate) use s2s_room_relay::owner_silent;
#[cfg(feature = "clustering")]
pub(crate) use s2s_room_relay::{
    relayed_remote_room_request, REMOTE_ROOM_REQUEST_MAILBOX_TIMEOUT,
    REMOTE_ROOM_REQUEST_REPLY_TIMEOUT,
};
pub(crate) mod co_hosted_rooms;
pub(crate) mod local_space_deletion;
pub(crate) mod local_space_events;
pub(crate) mod s2s_rooms;
pub(crate) mod s2s_spaces;
mod sasl;
mod send;
mod session_init;
mod state;
mod stream_management;
pub mod supervised_io;
pub(crate) mod tenancy;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_bindings;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_state;
mod timers;
mod transport_xml;

pub mod handlers;

pub(crate) use cleanup::redrive_local_muc_cleanup;
#[cfg(feature = "clustering")]
pub(crate) use cleanup::redrive_remote_muc_cleanup;
pub(crate) use cleanup::redrive_terminal_pending_rows_to_live_resource;
pub(crate) use cleanup::redrive_terminal_pending_rows_to_live_resource_with_cancel;
pub(crate) use cleanup::retain_abandoned_muc_occupancy_sweep;
#[cfg(feature = "clustering")]
pub(crate) use cleanup::retire_occupancy_before_bind;
pub(crate) use cleanup::run_durable_sm_sweep;
pub(crate) use cleanup::sweep_abandoned_muc_occupancy;
#[cfg(feature = "clustering")]
pub(crate) use cleanup::sweep_abandoned_room_occupancy;
pub use cleanup::MucCleanupOutcome;
pub(crate) use cleanup::{
    ack_departure_receipt, acknowledge_in_flight, ask_leave_bounded, echo_muc_self_unavailable,
    try_ack_departure_receipt, LeaveAskFailure,
};

/// Upper bound on a single `LeaveByRealJid` ask from the WS/janitor side: a
/// wedged room must not stall disconnect cleanup, the departure janitor, an
/// administrative removal, or an explicit leave's wait-class bounce.
pub(crate) const LEAVE_ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
pub(crate) use account_retirement::{close_live_streams, end_account_sessions, RetiredAccounts};
pub(crate) use cleanup::{
    broadcast_muc_leave_to_remaining_resumable, broadcast_muc_muji_clear_to_remaining_resumable,
    maybe_evict_empty_room, LeaveFanOutProgress,
};
pub use connection::router;
#[cfg(feature = "clustering")]
pub(crate) use handlers::iq::muc_admin_relay::{
    relayed_muc_admin_query, AdminListAnswer, MUC_ADMIN_QUERY_MAILBOX_TIMEOUT,
    MUC_ADMIN_QUERY_REPLY_TIMEOUT,
};
#[cfg(all(test, feature = "clustering"))]
pub(crate) use handlers::iq::muc_admin_relay::{AdminListDenial, AdminRoleEntry};
#[cfg(feature = "clustering")]
pub(crate) use handlers::muc_voice_relay::{
    MUC_VOICE_FORM_MAILBOX_TIMEOUT, MUC_VOICE_FORM_REPLY_TIMEOUT,
};
pub(crate) use local_departures::{
    InFlightLease, LocalDepartureItem, PendingLocalDeparture, PendingLocalMucDepartures,
    ACK_ABSENT_ROOM_RETRIES,
};
#[cfg(feature = "clustering")]
pub(crate) use state::MembershipGenerationFilter;
pub use state::{
    default_link_preview_resolve_permits, ActiveCallThread, DmCallThreadKey, DmPairKey, DmPinStore,
    PendingDmCallOffer, ProtocolServices, RemoteMucMemberships, ResolverAffiliationSyncSchedule,
    ResolverAffiliationSyncScheduler, ResolverAffiliationSyncWork, WebSocketDeps, WebSocketState,
    XmppServiceDomains,
};
pub(crate) use state::{ResolvedPrincipal, WsConnState};

pub(crate) use cleanup::{
    drain_destroy_completions, get_or_create_room_actor, get_room_actor, get_room_actor_result,
    is_muc_room_jid,
};
pub(crate) use muc_call_sfu::{
    note_participant_left_by_call_id, note_participant_left_from_webhook,
    observe_participant_sids_from_webhook,
};

pub(crate) use transport_xml::{
    build_iq_error_xml_typed, build_iq_error_xml_with_payload, build_iq_result_xml, element_to_xml,
    iq_to_xml, stanza_to_xml,
};
#[cfg(test)]
pub(crate) use waddle_xmpp::protocol::frame::parse_frame;
#[cfg(test)]
pub(crate) mod tests;
