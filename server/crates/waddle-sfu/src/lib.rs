//! LiveKit SFU bridge for Waddle's XMPP-native A/V calling.
//!
//! This crate is the *only* place where LiveKit-specific concerns
//! live. Its public API speaks typed Waddle values
//! ([`CallId`], [`Identity`], [`JoinToken`], [`TurnCredential`]) so the
//! XMPP layer can stay LiveKit-agnostic.
//!
//! Two layers are exposed:
//!
//! 1. The [`SfuService`] trait — the abstract surface consumed by
//!    [`waddle_xmpp`]'s Jingle / `extdisco:2` handlers. Publication
//!    uses a synchronous CAS. The async seams observe connected media before
//!    Muji authorization and wait for the tenant's revocation writes.
//! 2. The [`LiveKitSfu`] impl — the concrete bridge that signs JWTs
//!    against the `livekit-sfu-api-keys` Secret and tracks MUC focus
//!    state in-memory.
//!
//! See `server/crates/waddle-xmpp/src/protocol/handlers/jingle.rs` for
//! the consumer.

#![deny(unsafe_code)]

use std::future::Future;
use std::pin::Pin;
use waddle_xmpp_core::OccupancySessionGeneration;

mod admin;
mod call;
mod companions;
mod config;
mod correlation;
mod error;
mod livekit;
mod publications;
mod revocation;
mod tenant_calls;
mod token;
mod turn;
mod webhook;

pub use admin::{
    AdminCallObserver, AdminCallSite, AdminOp, CaptionProbeAdmin, ListedProbeRoom, ListedRoom,
    ListedRoomName, LiveKitAdmin, LiveParticipant, RoomOccupancy, TrackMuteOutcome,
};
pub use call::{
    CallBindingId, CallGeneration, CallId, CallState, CallTeardownIntentLite, Identity,
    MediaAccess, MediaAccessCounts, MediaCapabilities, ObservedCallSids, ParticipantAttributes,
    ParticipantRemovalCause, ParticipantSid, RoomSid, SessionBinding, SessionScopedTeardown,
    SidObservationDirection, SidObservationDisposition, TeardownDisposition, TeardownReceipt,
    TeardownResolution, TeardownTargetLite, TrackSid,
};
pub use companions::{
    CaptionWorkerName, Companion, CompanionProbeApi, CompanionProbeFuture, CompanionProbes,
    CompanionResults, CompanionSnapshot, CompanionState, CompanionStatus, LiveKitCompanionApi,
    ProbeRoomName, CAPTION_PROBE_TIMEOUT,
};
pub use config::{
    ApiKey, ApiSecret, FromEnvError, SfuConfig, TurnSharedSecret, WebsocketUrl,
    DEFAULT_TOKEN_TTL_SECONDS, DEFAULT_TURN_TTL_SECONDS, MAX_TOKEN_TTL_SECONDS,
    MAX_TURN_TTL_SECONDS, MIN_API_SECRET_BYTES,
};
pub use correlation::{CallCorrelationId, CORRELATION_ID_HEX_LEN};
pub use error::SfuError;
pub use livekit::{
    HangupPersistence, HangupRequest, LiveKitSfu, LiveKitTeardownExecutor, PreparedSfuRotation,
    SessionRegistration, TeardownExecution, TeardownFailureSink, TeardownOutbox,
    TeardownPersistenceOutcome, RECONCILE_CONCURRENCY, RECONCILE_GRACE_SECONDS,
};
pub use publications::{ParticipantPublications, TrackKind, TrackPublication, TrackSource};
pub use revocation::{
    JtiHash, RevokedJoinToken, RevokedTokenBatch, RevokedTokenReceipt, RevokedTokenSink,
};
pub use tenant_calls::{
    CallRoomOwner, CallTenantScope, CallsDenial, CallsQuotaDefaults, MintGrant, TenantCallsPolicy,
    MIN_TENANT_TOKEN_TTL_SECONDS,
};
pub use token::{JoinToken, Jti, Jwt, VideoGrant};
pub use turn::{TurnCredential, TurnEndpoint, TurnHost, TurnPassword, TurnUsername};
pub use webhook::{
    validate_webhook_authorization_header, verify_webhook_signature, webhook_issuer,
    LiveKitWebhookEvent, ParticipantEnvelope, ParticipantInfo, RoomEnvelope, RoomInfo, WebhookRoom,
    WebhookSigner, WebhookVerifyError,
};

mod router;
pub use router::{
    AccountSfuRoute, BindingRouteConflict, CallTeardownExecutors, DedicatedSfus, SfuRouter,
    TenantSfu,
};

mod service;
pub use service::LiveParticipantsFuture;
pub use service::ParticipantPreparationError;
pub use service::ParticipantPreparationFuture;
pub use service::ParticipantRegistrationExpectation;
pub use service::PendingMediaRetirement;
pub use service::ReconcileFuture;
pub use service::ReconcilePassSummary;
pub use service::SessionPublication;
pub use service::SfuReconciler;
pub use service::SfuService;
pub use service::SidEvidence;
pub use service::UnboundOccupantPolicy;
