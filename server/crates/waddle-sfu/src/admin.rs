//! LiveKit admin REST client.
//!
//! Talks the Twirp JSON protocol exposed by LiveKit's `RoomService`:
//! `POST /twirp/livekit.RoomService/{ListRooms,ListParticipants,`
//! `RemoveParticipant,UpdateParticipant,MutePublishedTrack,CreateRoom,DeleteRoom}` and the
//! AgentDispatchService's `CreateDispatch`.
//! Authentication is an HS256-signed admin JWT. LiveKit's
//! `RoomService` requires `roomCreate` for `DeleteRoom`, room-scoped
//! `roomAdmin` for participant operations, and `roomList` for
//! `ListRooms`; `DeleteRoom` is gated by
//! `pkg/service/roomservice.go`'s `EnsureCreatePermission`. Tokens
//! are minted per operation so those grants do not leak across
//! control-plane calls.
//!
//! Idempotency: LiveKit returns Twirp `not_found` (HTTP 404 or a 4xx
//! whose envelope's `code` is `"not_found"`) when the participant or
//! room is already gone. The teardown hot path runs unconditionally
//! so duplicate teardowns must succeed — those `not_found` shapes are
//! mapped to `Ok(())` here so callers never re-invoke retry logic for
//! a steady-state. The 4xx body match parses the Twirp error envelope
//! explicitly (not a substring match) so an unrelated error whose
//! human-readable message merely mentions "not found" still surfaces
//! as a failure.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use jsonwebtoken::{encode, EncodingKey, Header};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use url::Url;
use waddle_xmpp_core::OccupancySessionGeneration;

use crate::call::{
    CallBindingId, CallId, Identity, MediaAccess, MediaCapabilities, ParticipantAttributes,
    ParticipantRemovalCause, ParticipantSid, RoomSid, TeardownTargetLite, TrackSid,
};
use crate::companions::{CaptionWorkerName, ProbeRoomName};
use crate::config::{ApiKey, ApiSecret, WebsocketUrl};
use crate::error::SfuError;
use crate::publications::{ParticipantPublications, TrackPublication};
use crate::revocation::JtiHash;
use crate::token::JWT_CLOCK_SKEW;

/// TTL of every admin JWT minted by [`ReqwestLiveKitAdmin`]. Each
/// admin call is a single HTTP round-trip; a 60-second TTL with `nbf`
/// pre-dated by [`crate::token::JWT_CLOCK_SKEW`] absorbs typical NTP
/// skew without keeping a long-lived bearer token in flight. The
/// skew constant is shared with join-token minting (#1140).
const ADMIN_JWT_TTL: Duration = Duration::seconds(60);

/// HTTP timeout for admin requests. Tight because the call sites are
/// fire-and-forget from the teardown hot path: a stuck SFU must not
/// leak runtime tasks indefinitely.
const ADMIN_HTTP_TIMEOUT: StdDuration = StdDuration::from_secs(5);

/// Why Waddle is calling an SFU's admin API. Written as the admin token's
/// subject, so the SFU's access log says which code path acted; the token's
/// issuer is that SFU's own key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdminCallSite {
    /// Teardown or absence confirmation driven by a provider webhook.
    WebhookTeardown,
    /// The periodic sweep that compares the provider with durable and local state.
    Reconciliation,
    /// Forced end of calls on an SFU that was replaced.
    SfuDrain,
    /// A tenant owner requested the end of a live call.
    OwnerEndCall,
    /// A deployment operator requested the end of a live call.
    OperatorEndCall,
    /// A room moderator used a call control.
    HostControl,
    /// A participant's publish permission is brought in line with their
    /// voice in the room: on a voice change, and re-asserted by the periodic
    /// voice backstop.
    VoiceGrant,
    /// A participant's authorization or token was revoked.
    AuthorizationRevoked,
    /// Media cleanup after a participant departed or was displaced by
    /// their own newer session, and deleting a room that any departure or
    /// removal emptied.
    DepartureTeardown,
    /// Provider checks made while admitting a participant.
    Admission,
    /// Signaling-side repair that reads provider occupancy (Muji clear, call thread end).
    SignalingCleanup,
    /// An isolated companion readiness check.
    CompanionProbe,
}

impl AdminCallSite {
    pub const fn subject(self) -> &'static str {
        match self {
            Self::WebhookTeardown => "waddle:webhook-teardown",
            Self::Reconciliation => "waddle:reconciliation",
            Self::SfuDrain => "waddle:sfu-drain",
            Self::OwnerEndCall => "waddle:owner-end-call",
            Self::OperatorEndCall => "waddle:operator-end-call",
            Self::HostControl => "waddle:host-control",
            Self::VoiceGrant => "waddle:voice-grant",
            Self::AuthorizationRevoked => "waddle:authorization-revoked",
            Self::DepartureTeardown => "waddle:departure-teardown",
            Self::Admission => "waddle:admission",
            Self::SignalingCleanup => "waddle:signaling-cleanup",
            Self::CompanionProbe => "waddle:companion-probe",
        }
    }

    pub const fn for_teardown(target: &TeardownTargetLite) -> Self {
        match target {
            TeardownTargetLite::RemovedParticipant {
                cause: ParticipantRemovalCause::Moderation,
                ..
            } => Self::HostControl,
            TeardownTargetLite::RemovedParticipant {
                cause:
                    ParticipantRemovalCause::AuthorizationRevoked
                    | ParticipantRemovalCause::ObservedRevokedCredential,
                ..
            } => Self::AuthorizationRevoked,
            TeardownTargetLite::Participant { .. }
            | TeardownTargetLite::DisplacedParticipant { .. }
            | TeardownTargetLite::Room => Self::DepartureTeardown,
        }
    }
}

/// LiveKit control-plane operation reported to [`AdminCallObserver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminOp {
    DeleteRoom,
    RemoveParticipant,
    UpdateParticipant,
    ListRooms,
    RoomOccupancy,
    RoomPublications,
    MutePublishedTrack,
}

/// Whether LiveKit found the addressed publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackMuteOutcome {
    Applied,
    Missing,
}

/// Observer for final LiveKit admin failures after idempotent
/// `not_found` responses have been normalized to success.
pub trait AdminCallObserver: Send + Sync + 'static {
    fn admin_call_failed(&self, op: AdminOp);

    fn revocation_sink_missing(&self) {}
}

impl AdminCallObserver for () {
    fn admin_call_failed(&self, _op: AdminOp) {}
}

/// LiveKit's own view of who is connected to a room.
///
/// The split is load-bearing (#1445): `waddle` holds the participants
/// whose identity round-trips to a JID we minted, and `foreign` counts
/// everyone else — an egress recorder, a SIP or ingress participant,
/// anything not issued by this server. Ghost reconciliation may only
/// ever reason about `waddle` entries (a foreign participant cannot be
/// a registry ghost we own), but an emptiness decision MUST consider
/// `foreign` too: deleting a room because the only occupant left is
/// the recorder would kill the recording.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomOccupancy {
    /// Connected participants this server minted tokens for, with the
    /// LiveKit participant SID when the listing supplied one. Reconciliation
    /// carries that SID into restored registry entries so SID-fenced teardown
    /// remains decidable after a process restart.
    pub waddle: Vec<LiveParticipant>,
    /// Connected participants whose identity is not one of ours.
    pub foreign: usize,
}

/// One authenticated provider observation. Generation is media evidence only;
/// it does not establish logical MUC occupancy after restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveParticipant {
    pub identity: Identity,
    pub participant_sid: Option<ParticipantSid>,
    pub media_generation: Option<OccupancySessionGeneration>,
    pub binding_id: Option<CallBindingId>,
    pub jti_hash: Option<JtiHash>,
    /// Whether the SFU lets this connection publish, when its listing said
    /// so in a form that can be trusted; `None` otherwise.
    pub media_access: Option<MediaAccess>,
}

/// A LiveKit room name classified once at the admin boundary (#1612
/// review round 8): LiveKit may co-host rooms Waddle does not own, so
/// the raw listing string is parsed here and never crosses the public
/// [`LiveKitAdmin`] trait untyped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListedRoomName {
    /// A name Waddle minted — it parses as a [`CallId`].
    Waddle(CallId),
    /// Any other co-hosted room (egress, SIP, third-party); retained
    /// only for diagnostics and never routed into Waddle state.
    Foreign(String),
}

impl ListedRoomName {
    pub fn classify(name: String) -> Self {
        match CallId::try_new(name.clone()) {
            Ok(call_id) => Self::Waddle(call_id),
            Err(_) => Self::Foreign(name),
        }
    }

    pub fn as_waddle(&self) -> Option<&CallId> {
        match self {
            Self::Waddle(call_id) => Some(call_id),
            Self::Foreign(_) => None,
        }
    }
}

/// An active LiveKit room returned by `RoomService.ListRooms`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedRoom {
    pub name: ListedRoomName,
    pub sid: Option<RoomSid>,
    pub num_participants: Option<u64>,
}

impl RoomOccupancy {
    /// True when the only connected participant LiveKit reports is
    /// `departing` (or nobody at all). LiveKit's list can still echo
    /// the participant whose `RemoveParticipant` was just issued, so
    /// that one identity does not count as occupancy — but any other
    /// Waddle participant (typically registered by another replica)
    /// or ANY foreign participant does.
    pub fn is_empty_except(&self, departing: &Identity) -> bool {
        self.foreign == 0
            && self
                .waddle
                .iter()
                .all(|participant| &participant.identity == departing)
    }
}

/// A room created by a caption probe, with its creation time from LiveKit.
pub struct ListedProbeRoom {
    pub name: ProbeRoomName,
    pub created_at: DateTime<Utc>,
}

/// LiveKit admin operations on the isolated caption probe rooms.
pub trait CaptionProbeAdmin: Send + Sync + 'static {
    fn create_probe_room<'a>(
        &'a self,
        room: &'a ProbeRoomName,
        empty_timeout_secs: u32,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>>;

    fn dispatch_probe_agent<'a>(
        &'a self,
        room: &'a ProbeRoomName,
        worker: &'a CaptionWorkerName,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>>;

    fn probe_agent_joined<'a>(
        &'a self,
        room: &'a ProbeRoomName,
        worker: &'a CaptionWorkerName,
    ) -> Pin<Box<dyn Future<Output = Result<bool, SfuError>> + Send + 'a>>;

    fn delete_probe_room<'a>(
        &'a self,
        room: &'a ProbeRoomName,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>>;

    fn list_probe_rooms(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ListedProbeRoom>, SfuError>> + Send + '_>>;
}

/// Abstract LiveKit admin operations. Public so integration tests in
/// consuming crates (e.g. `waddle-xmpp`'s XEP-0272 Muji suite) can
/// inject a recording mock via [`crate::LiveKitSfu::with_admin`]; the
/// production implementation is [`ReqwestLiveKitAdmin`] and is
/// constructed automatically by [`crate::LiveKitSfu::try_new`].
pub trait LiveKitAdmin: Send + Sync + 'static {
    /// List every active LiveKit room. This uses the cluster-wide
    /// `roomList` grant rather than a room-scoped `roomAdmin` grant.
    fn list_rooms(
        &self,
        site: AdminCallSite,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ListedRoom>, SfuError>> + Send + '_>>;

    /// Look up one exact room. Test adapters may reuse their inventory;
    /// production sends LiveKit's names filter instead of a global listing.
    fn lookup_room<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ListedRoom>, SfuError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(self
                .list_rooms(site)
                .await?
                .into_iter()
                .find(|candidate| candidate.name.as_waddle() == Some(room)))
        })
    }

    fn remove_participant<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
        identity: &'a Identity,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>>;

    fn delete_room<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>>;

    /// Replace a live participant's publish/subscribe permission.
    /// LiveKit applies the new permission immediately and
    /// force-unpublishes any track the participant is no longer
    /// allowed to publish, so a mid-call XEP-0045 voice revocation
    /// takes effect without disconnecting the participant. A
    /// `not_found` participant resolves to `Ok(())`: they already
    /// left, so the desired post-condition ("not publishing") holds.
    fn update_participant<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
        identity: &'a Identity,
        capabilities: MediaCapabilities,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>>;

    /// Mute only the publication named by this SID.
    fn mute_published_track<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
        identity: &'a Identity,
        track_sid: &'a TrackSid,
    ) -> Pin<Box<dyn Future<Output = Result<TrackMuteOutcome, SfuError>> + Send + 'a>>;

    /// Snapshot the publications of participants with Waddle identities.
    fn room_publications<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ParticipantPublications>, SfuError>> + Send + 'a>>;

    /// Who LiveKit currently reports as connected to `room` — the
    /// authoritative cross-replica answer to "is anyone actually in
    /// this call right now". Used by the reconciliation backstop to
    /// detect registry ghosts (lost `participant_left` /
    /// `room_finished` webhooks) and by the teardown path to confirm
    /// emptiness before `DeleteRoom` (#1445). A `not_found` room
    /// (LiveKit GC'd it or never saw it) resolves to an empty
    /// occupancy — nobody is connected — not an error.
    fn room_occupancy<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<RoomOccupancy, SfuError>> + Send + 'a>>;
}

/// Production admin client. Holds a long-lived `reqwest::Client` so
/// connection pool + TLS state are reused across teardowns.
#[derive(Clone)]
pub(crate) struct ReqwestLiveKitAdmin {
    http: reqwest::Client,
    base_url: Url,
    api_key: ApiKey,
    api_secret: ApiSecret,
    observer: Arc<dyn AdminCallObserver>,
}

impl ReqwestLiveKitAdmin {
    /// Build a new admin client. `base_url` is the LiveKit admin REST
    /// origin (`https://sfu.example.com/`); typically derived from the
    /// client-facing websocket URL via [`admin_base_url_from_ws`].
    pub(crate) fn try_new(
        base_url: Url,
        api_key: ApiKey,
        api_secret: ApiSecret,
    ) -> Result<Self, SfuError> {
        Self::new_with_observer(base_url, api_key, api_secret, Arc::new(()))
    }

    pub(crate) fn new_with_observer(
        base_url: Url,
        api_key: ApiKey,
        api_secret: ApiSecret,
        observer: Arc<dyn AdminCallObserver>,
    ) -> Result<Self, SfuError> {
        let http = reqwest::Client::builder()
            .timeout(ADMIN_HTTP_TIMEOUT)
            // Reject every redirect: an admin-token Bearer carrying
            // root rights over LiveKit rooms must not be replayed
            // against an attacker-controlled origin if the SFU host
            // is compromised or misconfigured to issue 30x to a
            // foreign URL. Mirrors the convention in
            // `server/crates/waddle-xmpp/src/push/sender.rs`.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(SfuError::AdminHttpInit)?;
        Ok(Self {
            http,
            base_url,
            api_key,
            api_secret,
            observer,
        })
    }

    fn mint_admin_token(&self, site: AdminCallSite, room: &CallId) -> Result<String, SfuError> {
        self.mint_token(
            site,
            AdminGrant {
                room: Some(room.as_str().to_string()),
                room_admin: true,
                room_create: false,
                room_list: false,
            },
        )
    }

    fn mint_delete_room_token(
        &self,
        site: AdminCallSite,
        room: &CallId,
    ) -> Result<String, SfuError> {
        self.mint_token(
            site,
            AdminGrant {
                room: Some(room.as_str().to_string()),
                room_admin: true,
                room_create: true,
                room_list: false,
            },
        )
    }

    fn mint_list_rooms_token(&self, site: AdminCallSite) -> Result<String, SfuError> {
        self.mint_token(
            site,
            AdminGrant {
                room: None,
                room_admin: false,
                room_create: false,
                room_list: true,
            },
        )
    }

    fn mint_token(&self, site: AdminCallSite, video: AdminGrant) -> Result<String, SfuError> {
        let now = Utc::now();
        let claims = AdminClaims {
            iss: self.api_key.as_str().to_string(),
            // Admin tokens name the acting Waddle code path, not a
            // participant. The issuer still identifies the SFU's API key.
            sub: site.subject().to_string(),
            iat: now.timestamp(),
            nbf: (now - JWT_CLOCK_SKEW).timestamp(),
            exp: (now + ADMIN_JWT_TTL).timestamp(),
            video,
        };
        let key = EncodingKey::from_secret(self.api_secret.as_bytes());
        encode(&Header::new(jsonwebtoken::Algorithm::HS256), &claims, &key)
            .map_err(SfuError::JwtSigning)
    }

    fn observe<T>(&self, op: AdminOp, result: Result<T, SfuError>) -> Result<T, SfuError> {
        if result.is_err() {
            self.observer.admin_call_failed(op);
        }
        result
    }

    async fn post<B: Serialize>(
        &self,
        site: AdminCallSite,
        room: &CallId,
        path: &str,
        body: &B,
    ) -> Result<(), SfuError> {
        let token = self.mint_admin_token(site, room)?;
        self.post_with_token(token, path, body).await
    }

    async fn post_delete<B: Serialize>(
        &self,
        site: AdminCallSite,
        room: &CallId,
        path: &str,
        body: &B,
    ) -> Result<(), SfuError> {
        let token = self.mint_delete_room_token(site, room)?;
        self.post_with_token(token, path, body).await
    }

    async fn post_with_token<B: Serialize>(
        &self,
        token: String,
        path: &str,
        body: &B,
    ) -> Result<(), SfuError> {
        let resp = self.send(&token, path, body).await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let body = resp.text().await.unwrap_or_default();
        normalize_empty_response(status, body)
    }

    async fn send<B: Serialize>(
        &self,
        token: &str,
        path: &str,
        body: &B,
    ) -> Result<reqwest::Response, SfuError> {
        let url = self.base_url.join(path).map_err(SfuError::AdminUrl)?;
        self.http
            .post(url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(SfuError::AdminRequest)
    }

    async fn post_probe<B: Serialize>(
        &self,
        room: &ProbeRoomName,
        room_create: bool,
        path: &str,
        body: &B,
    ) -> Result<reqwest::Response, SfuError> {
        let token = self.probe_token(room, room_create)?;
        let response = self.send(&token, path, body).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(SfuError::AdminCallFailed {
                status: status.as_u16(),
                body: String::new(),
            });
        }
        Ok(response)
    }

    fn probe_token(&self, room: &ProbeRoomName, room_create: bool) -> Result<String, SfuError> {
        self.mint_token(
            AdminCallSite::CompanionProbe,
            AdminGrant {
                room: Some(room.as_str().to_owned()),
                room_admin: !room_create,
                room_create,
                room_list: false,
            },
        )
    }

    /// Like [`Self::post`] but deserializes the response body. Returns
    /// `Ok(None)` for the Twirp `not_found` shapes (HTTP 404 or a 4xx
    /// whose envelope `code` is `"not_found"`) so callers can treat a
    /// missing room as "no participants" rather than an error.
    async fn post_returning<B: Serialize, R: for<'de> Deserialize<'de>>(
        &self,
        site: AdminCallSite,
        room: &CallId,
        path: &str,
        body: &B,
    ) -> Result<Option<R>, SfuError> {
        let token = self.mint_admin_token(site, room)?;
        let url = self.base_url.join(path).map_err(SfuError::AdminUrl)?;
        let resp = self
            .http
            .post(url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(SfuError::AdminRequest)?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status.is_success() {
            let parsed = resp.json::<R>().await.map_err(SfuError::AdminRequest)?;
            return Ok(Some(parsed));
        }
        let body = resp.text().await.unwrap_or_default();
        if status.is_client_error() && is_twirp_not_found(&body) {
            return Ok(None);
        }
        Err(SfuError::AdminCallFailed {
            status: status.as_u16(),
            body: truncate(body, 256),
        })
    }
    async fn list_participants<T: DeserializeOwned>(
        &self,
        site: AdminCallSite,
        room: &CallId,
    ) -> Result<Vec<ListedParticipant<T>>, SfuError> {
        self.post_returning::<_, ListParticipantsResponse<T>>(
            site,
            room,
            "twirp/livekit.RoomService/ListParticipants",
            &ListParticipantsRequest {
                room: room.as_str(),
            },
        )
        .await
        .map(|result| {
            result
                .map(|response| response.participants)
                .unwrap_or_default()
        })
    }

    async fn list_rooms_with_names(
        &self,
        site: AdminCallSite,
        names: Vec<String>,
    ) -> Result<Vec<ListedRoom>, SfuError> {
        let result = self.fetch_room_inventory(site, names).await;
        self.observe(AdminOp::ListRooms, result)
    }

    async fn fetch_room_inventory<R: serde::de::DeserializeOwned>(
        &self,
        site: AdminCallSite,
        names: Vec<String>,
    ) -> Result<Vec<R>, SfuError> {
        let token = self.mint_list_rooms_token(site)?;
        let response = self
            .send(
                &token,
                "twirp/livekit.RoomService/ListRooms",
                &ListRoomsRequest { names },
            )
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response
                .json::<ListRoomsResponse<R>>()
                .await
                .map_err(SfuError::AdminRequest)?
                .rooms);
        }
        let body = response.text().await.unwrap_or_default();
        Err(SfuError::AdminCallFailed {
            status: status.as_u16(),
            body: truncate(body, 256),
        })
    }
}

impl CaptionProbeAdmin for ReqwestLiveKitAdmin {
    fn create_probe_room<'a>(
        &'a self,
        room: &'a ProbeRoomName,
        empty_timeout: u32,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>> {
        Box::pin(async move {
            self.post_probe(
                room,
                true,
                "twirp/livekit.RoomService/CreateRoom",
                &CreateProbeRoomRequest {
                    name: room.as_str(),
                    empty_timeout,
                },
            )
            .await?;
            Ok(())
        })
    }

    fn dispatch_probe_agent<'a>(
        &'a self,
        room: &'a ProbeRoomName,
        worker: &'a CaptionWorkerName,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>> {
        Box::pin(async move {
            self.post_probe(
                room,
                false,
                "twirp/livekit.AgentDispatchService/CreateDispatch",
                &CreateProbeDispatchRequest {
                    room: room.as_str(),
                    agent_name: worker.as_str(),
                },
            )
            .await?;
            Ok(())
        })
    }

    fn probe_agent_joined<'a>(
        &'a self,
        room: &'a ProbeRoomName,
        worker: &'a CaptionWorkerName,
    ) -> Pin<Box<dyn Future<Output = Result<bool, SfuError>> + Send + 'a>> {
        Box::pin(async move {
            let result: ProbeParticipantsResponse = self
                .post_probe(
                    room,
                    false,
                    "twirp/livekit.RoomService/ListParticipants",
                    &ListParticipantsRequest {
                        room: room.as_str(),
                    },
                )
                .await?
                .json()
                .await
                .map_err(SfuError::AdminRequest)?;
            Ok(result
                .participants
                .iter()
                .any(|participant| participant.joined_as(worker)))
        })
    }

    fn delete_probe_room<'a>(
        &'a self,
        room: &'a ProbeRoomName,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>> {
        Box::pin(async move {
            let token = self.probe_token(room, true)?;
            self.post_with_token(
                token,
                "twirp/livekit.RoomService/DeleteRoom",
                &DeleteRoomRequest {
                    room: room.as_str().to_owned(),
                },
            )
            .await
        })
    }

    fn list_probe_rooms(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ListedProbeRoom>, SfuError>> + Send + '_>> {
        Box::pin(async move {
            Ok(self
                .fetch_room_inventory::<ListedProbeRoomWire>(
                    AdminCallSite::CompanionProbe,
                    Vec::new(),
                )
                .await?
                .into_iter()
                .filter_map(ListedProbeRoomWire::into_probe_room)
                .collect())
        })
    }
}

impl LiveKitAdmin for ReqwestLiveKitAdmin {
    fn list_rooms(
        &self,
        site: AdminCallSite,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ListedRoom>, SfuError>> + Send + '_>> {
        Box::pin(self.list_rooms_with_names(site, Vec::new()))
    }

    fn lookup_room<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ListedRoom>, SfuError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(self
                .list_rooms_with_names(site, vec![room.as_str().to_owned()])
                .await?
                .into_iter()
                .find(|candidate| candidate.name.as_waddle() == Some(room)))
        })
    }

    fn remove_participant<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
        identity: &'a Identity,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>> {
        let body = RemoveParticipantRequest {
            room: room.as_str().to_string(),
            identity: identity.as_livekit_identity(),
        };
        Box::pin(async move {
            let result = self
                .post(
                    site,
                    room,
                    "twirp/livekit.RoomService/RemoveParticipant",
                    &body,
                )
                .await;
            self.observe(AdminOp::RemoveParticipant, result)
        })
    }

    fn delete_room<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>> {
        let body = DeleteRoomRequest {
            room: room.as_str().to_string(),
        };
        Box::pin(async move {
            let result = self
                .post_delete(site, room, "twirp/livekit.RoomService/DeleteRoom", &body)
                .await;
            self.observe(AdminOp::DeleteRoom, result)
        })
    }

    fn update_participant<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
        identity: &'a Identity,
        capabilities: MediaCapabilities,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>> {
        let body = UpdateParticipantRequest {
            room: room.as_str().to_string(),
            identity: identity.as_livekit_identity(),
            permission: ParticipantPermission::from_capabilities(capabilities),
        };
        Box::pin(async move {
            let result = self
                .post(
                    site,
                    room,
                    "twirp/livekit.RoomService/UpdateParticipant",
                    &body,
                )
                .await;
            self.observe(AdminOp::UpdateParticipant, result)
        })
    }

    fn mute_published_track<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
        identity: &'a Identity,
        track_sid: &'a TrackSid,
    ) -> Pin<Box<dyn Future<Output = Result<TrackMuteOutcome, SfuError>> + Send + 'a>> {
        Box::pin(async move {
            let result = self
                .post_returning::<_, MutePublishedTrackResponse>(
                    site,
                    room,
                    "twirp/livekit.RoomService/MutePublishedTrack",
                    &MutePublishedTrackRequest {
                        room: room.as_str(),
                        identity: identity.as_livekit_identity(),
                        track_sid: track_sid.as_str(),
                        muted: true,
                    },
                )
                .await
                .and_then(
                    |response| match response.and_then(|response| response.track) {
                        Some(track) if track.sid == *track_sid && track.muted => {
                            Ok(TrackMuteOutcome::Applied)
                        }
                        Some(_) => Err(SfuError::UnexpectedTrackMuteResponse),
                        // LiveKit also returns a successful response with no
                        // track when the participant's old SID disappeared.
                        None => Ok(TrackMuteOutcome::Missing),
                    },
                );
            self.observe(AdminOp::MutePublishedTrack, result)
        })
    }

    fn room_publications<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ParticipantPublications>, SfuError>> + Send + 'a>>
    {
        Box::pin(async move {
            let listing = self
                .list_participants::<Vec<TrackPublication>>(site, room)
                .await;
            Ok(self
                .observe(AdminOp::RoomPublications, listing)?
                .into_iter()
                .filter_map(|participant| {
                    let jid = participant.identity.parse::<jid::FullJid>().ok()?;
                    Some(ParticipantPublications {
                        identity: Identity::from_jid(jid),
                        binding_id: participant.attributes.binding_id,
                        tracks: participant.tracks.unwrap_or_default(),
                    })
                })
                .collect())
        })
    }

    fn room_occupancy<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<RoomOccupancy, SfuError>> + Send + 'a>> {
        Box::pin(async move {
            let mut occupancy = RoomOccupancy::default();
            // Non-JID participants count toward emptiness but are never
            // owned Waddle sessions. Reconciliation does not need tracks.
            let listing = self.list_participants::<IgnoredAny>(site, room).await;
            for participant in self.observe(AdminOp::RoomOccupancy, listing)? {
                match participant.identity.parse::<jid::FullJid>() {
                    Ok(jid) => occupancy.waddle.push(LiveParticipant {
                        identity: Identity::from_jid(jid),
                        participant_sid: participant.sid,
                        media_generation: participant.attributes.media_generation,
                        binding_id: participant.attributes.binding_id,
                        jti_hash: participant.attributes.jti_hash,
                        media_access: participant
                            .permission
                            .and_then(ListedPermission::media_access),
                    }),
                    Err(_) => occupancy.foreign += 1,
                }
            }
            Ok(occupancy)
        })
    }
}

/// Derive the LiveKit admin REST origin from the client-facing
/// websocket URL. Both endpoints sit on the same Go binary in a
/// stock LiveKit deployment, so swapping the scheme
/// (`wss://` → `https://`, `ws://` → `http://`) and pinning the path
/// at `/` gives the right base. Userinfo, query, and fragment are
/// stripped: an operator who happened to set
/// `LIVEKIT_WS_URL=wss://user:pass@sfu/` must not leak basic-auth
/// alongside the admin Bearer.
pub(crate) fn admin_base_url_from_ws(ws_url: &WebsocketUrl) -> Result<Url, SfuError> {
    let mut url: Url = ws_url.as_str().parse().map_err(SfuError::AdminUrl)?;
    let target = match url.scheme() {
        "wss" => "https",
        "ws" => "http",
        other => return Err(SfuError::AdminScheme(other.to_string())),
    };
    url.set_scheme(target)
        .map_err(|_| SfuError::AdminScheme(target.to_string()))?;
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    // Best-effort strip of any embedded userinfo. `set_username`
    // and `set_password` only fail when the URL has no host, which
    // a `WebsocketUrl` always does.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Ok(url)
}

#[derive(Serialize)]
struct AdminClaims {
    iss: String,
    sub: String,
    iat: i64,
    nbf: i64,
    exp: i64,
    video: AdminGrant,
}

#[derive(Serialize)]
struct AdminGrant {
    /// Room-scoped grant for least-privilege: the admin token may
    /// only touch the call we're tearing down. LiveKit honours
    /// per-room scoping of `roomAdmin`.
    #[serde(skip_serializing_if = "Option::is_none")]
    room: Option<String>,
    #[serde(rename = "roomAdmin")]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    room_admin: bool,
    /// `DeleteRoom` is gated by `EnsureCreatePermission` in
    /// livekit-server's `pkg/service/roomservice.go`.
    #[serde(rename = "roomCreate")]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    room_create: bool,
    #[serde(rename = "roomList")]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    room_list: bool,
}

/// Twirp body for `livekit.RoomService/ListRooms`. An empty `names`
/// filter requests all active rooms.
#[derive(Default, Serialize)]
struct ListRoomsRequest {
    names: Vec<String>,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "R: Deserialize<'de>"))]
struct ListRoomsResponse<R> {
    #[serde(default)]
    rooms: Vec<R>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedProbeRoomWire {
    name: String,
    #[serde(default, deserialize_with = "deserialize_optional_u64")]
    creation_time: Option<u64>,
}

impl ListedProbeRoomWire {
    fn into_probe_room(self) -> Option<ListedProbeRoom> {
        let name = ProbeRoomName::parse(self.name)?;
        let timestamp = i64::try_from(self.creation_time?).ok()?;
        if timestamp == 0 {
            return None;
        }
        let created_at = DateTime::from_timestamp_secs(timestamp)?;
        Some(ListedProbeRoom { name, created_at })
    }
}

#[derive(Deserialize)]
struct ListedRoomWire {
    name: String,
    sid: Option<RoomSid>,
    #[serde(default, deserialize_with = "deserialize_optional_u64")]
    #[serde(rename = "numParticipants")]
    num_participants: Option<u64>,
}

impl From<ListedRoomWire> for ListedRoom {
    fn from(room: ListedRoomWire) -> Self {
        Self {
            name: ListedRoomName::classify(room.name),
            sid: room.sid,
            num_participants: room.num_participants,
        }
    }
}

impl<'de> Deserialize<'de> for ListedRoom {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        ListedRoomWire::deserialize(deserializer).map(Into::into)
    }
}

fn deserialize_optional_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum WireU64 {
        Number(u64),
        String(String),
    }

    match Option::<WireU64>::deserialize(deserializer)? {
        Some(WireU64::Number(value)) => Ok(Some(value)),
        Some(WireU64::String(value)) => value.parse().map(Some).map_err(serde::de::Error::custom),
        None => Ok(None),
    }
}

/// Twirp body for `livekit.RoomService/RemoveParticipant`. Typed so
/// the wire boundary is the only place that turns a typed value into
/// JSON, matching the project's typed-payloads hard rule.
#[derive(Serialize)]
struct RemoveParticipantRequest {
    room: String,
    identity: String,
}

/// Twirp body for `livekit.RoomService/DeleteRoom`.
#[derive(Serialize)]
struct DeleteRoomRequest {
    room: String,
}

/// Twirp body for `livekit.RoomService/UpdateParticipant`. Only the
/// `permission` field is sent alongside the addressing pair; LiveKit
/// treats absent `metadata`/`name` as "leave unchanged".
#[derive(Serialize)]
struct UpdateParticipantRequest {
    room: String,
    identity: String,
    permission: ParticipantPermission,
}

/// LiveKit `ParticipantPermission` message. Field vocabulary matches
/// the `VideoGrant` camelCase names in [`crate::token`] so the mint
/// grant and the live-update grant stay in the same terms.
#[derive(Serialize)]
struct ParticipantPermission {
    #[serde(rename = "canSubscribe")]
    can_subscribe: bool,
    #[serde(rename = "canPublish")]
    can_publish: bool,
    #[serde(rename = "canPublishData")]
    can_publish_data: bool,
    #[serde(rename = "canUpdateMetadata")]
    can_update_metadata: bool,
}

impl ParticipantPermission {
    fn from_capabilities(capabilities: MediaCapabilities) -> Self {
        Self {
            can_subscribe: capabilities.can_subscribe,
            can_publish: capabilities.can_publish,
            can_publish_data: capabilities.can_publish_data,
            can_update_metadata: false,
        }
    }
}

#[derive(Serialize)]
struct MutePublishedTrackRequest<'a> {
    room: &'a str,
    identity: String,
    track_sid: &'a str,
    muted: bool,
}

#[derive(Deserialize)]
struct MutePublishedTrackResponse {
    track: Option<TrackPublication>,
}

/// Twirp body for `livekit.RoomService/ListParticipants`.
#[derive(Serialize)]
struct ListParticipantsRequest<'a> {
    room: &'a str,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct ListParticipantsResponse<T = IgnoredAny> {
    #[serde(default)]
    participants: Vec<ListedParticipant<T>>,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct ListedParticipant<T> {
    #[serde(default)]
    identity: String,
    #[serde(default)]
    sid: Option<ParticipantSid>,
    #[serde(default)]
    attributes: ParticipantAttributes,
    #[serde(default)]
    tracks: Option<T>,
    #[serde(default)]
    permission: Option<ListedPermission>,
}

/// LiveKit's `ParticipantPermission` as a listing returns it. Proto JSON
/// leaves out a `false`, and the field names are camelCase by default but
/// snake_case if the server is configured to keep proto names, so an absent
/// `canPublish` alone proves nothing. Every token Waddle mints may
/// subscribe: only a permission that says so is read, and then an absent
/// `canPublish` means it is false.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct ListedPermission {
    #[serde(default, rename = "canSubscribe", alias = "can_subscribe")]
    can_subscribe: bool,
    #[serde(default, rename = "canPublish", alias = "can_publish")]
    can_publish: bool,
}

impl ListedPermission {
    fn media_access(self) -> Option<MediaAccess> {
        self.can_subscribe.then_some(if self.can_publish {
            MediaAccess::Publisher
        } else {
            MediaAccess::Viewer
        })
    }
}

#[derive(Serialize)]
struct CreateProbeRoomRequest<'a> {
    name: &'a str,
    empty_timeout: u32,
}

#[derive(Serialize)]
struct CreateProbeDispatchRequest<'a> {
    room: &'a str,
    agent_name: &'a str,
}

#[derive(Deserialize)]
struct ProbeParticipantsResponse {
    #[serde(default)]
    participants: Vec<ProbeParticipant>,
}

#[derive(Deserialize)]
struct ProbeParticipant {
    #[serde(default)]
    kind: ProbeParticipantKind,
    #[serde(default)]
    state: ProbeParticipantState,
    #[serde(default)]
    attributes: ProbeParticipantAttributes,
}

impl ProbeParticipant {
    fn joined_as(&self, worker: &CaptionWorkerName) -> bool {
        matches!(self.kind, ProbeParticipantKind::Agent)
            && matches!(
                self.state,
                ProbeParticipantState::Joined | ProbeParticipantState::Active
            )
            && self.attributes.agent_name.as_deref() == Some(worker.as_str())
    }
}

// LiveKit stamps this attribute when it assigns a job. The name excludes
// unnamed agents automatically dispatched when the room opens.
#[derive(Default, Deserialize)]
struct ProbeParticipantAttributes {
    #[serde(rename = "lk.agent_name")]
    agent_name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ProbeParticipantKind {
    Agent,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ProbeParticipantState {
    Joined,
    Active,
    #[default]
    #[serde(other)]
    Other,
}

/// Twirp error envelope: a JSON object with `code` and `msg` fields
/// returned by LiveKit for any 4xx response. Only `code` is read
/// here; `msg` is human-text and may carry the operator's room name
/// verbatim, so it intentionally never participates in control flow.
#[derive(Deserialize)]
struct TwirpError {
    code: Option<String>,
}

fn is_twirp_not_found(body: &str) -> bool {
    serde_json::from_str::<TwirpError>(body)
        .ok()
        .and_then(|env| env.code)
        .is_some_and(|c| c == "not_found")
}

fn normalize_empty_response(status: reqwest::StatusCode, body: String) -> Result<(), SfuError> {
    if status == reqwest::StatusCode::NOT_FOUND
        || (status.is_client_error() && is_twirp_not_found(&body))
    {
        return Ok(());
    }
    Err(SfuError::AdminCallFailed {
        status: status.as_u16(),
        body: truncate(body, 256),
    })
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() <= max {
        return s;
    }
    // Truncate on a char boundary so the ellipsis attaches to valid
    // UTF-8. `floor_char_boundary` is unstable, so walk char_indices
    // and stop at the last index that fits within `max`.
    let mut boundary = 0;
    for (idx, _) in s.char_indices() {
        if idx > max {
            break;
        }
        boundary = idx;
    }
    s.truncate(boundary);
    s.push('…');
    s
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use jsonwebtoken::{decode, DecodingKey, Validation};
    use serde::Deserialize;

    use super::*;

    #[derive(Deserialize)]
    struct DecodedAdminClaims {
        iss: String,
        sub: String,
        iat: i64,
        nbf: i64,
        exp: i64,
        video: serde_json::Value,
    }

    fn decode_claims(token: &str) -> DecodedAdminClaims {
        let mut validation = Validation::new(jsonwebtoken::Algorithm::HS256);
        validation.validate_exp = false;
        validation.required_spec_claims.clear();
        decode::<DecodedAdminClaims>(
            token,
            &DecodingKey::from_secret(b"test-secret-test-secret-test-secret"),
            &validation,
        )
        .expect("admin token decodes")
        .claims
    }

    fn decode_grant(token: &str) -> serde_json::Value {
        decode_claims(token).video
    }

    fn test_admin() -> ReqwestLiveKitAdmin {
        ReqwestLiveKitAdmin::try_new(
            Url::parse("http://127.0.0.1/").expect("base URL"),
            ApiKey::new("test-key".to_owned()),
            ApiSecret::from_text("test-secret-test-secret-test-secret").expect("API secret"),
        )
        .expect("admin client")
    }

    #[derive(Default)]
    struct RecordingObserver(Mutex<Vec<AdminOp>>);

    impl AdminCallObserver for RecordingObserver {
        fn admin_call_failed(&self, op: AdminOp) {
            self.0.lock().expect("observer lock").push(op);
        }
    }

    fn test_admin_with_observer(
        base_url: Url,
        observer: Arc<dyn AdminCallObserver>,
    ) -> ReqwestLiveKitAdmin {
        ReqwestLiveKitAdmin::new_with_observer(
            base_url,
            ApiKey::new("test-key".to_owned()),
            ApiSecret::from_text("test-secret-test-secret-test-secret").expect("API secret"),
            observer,
        )
        .expect("admin client")
    }

    #[test]
    fn observer_records_final_admin_error() {
        let observer = Arc::new(RecordingObserver::default());
        let admin = test_admin_with_observer(
            Url::parse("http://127.0.0.1/").expect("base URL"),
            observer.clone(),
        );

        let result = normalize_empty_response(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "boom".to_owned(),
        );
        assert!(admin.observe(AdminOp::RemoveParticipant, result).is_err());
        assert_eq!(
            observer.0.lock().expect("observer lock").as_slice(),
            &[AdminOp::RemoveParticipant]
        );
    }

    #[test]
    fn observer_ignores_not_found_normalized_to_success() {
        let observer = Arc::new(RecordingObserver::default());
        let admin = test_admin_with_observer(
            Url::parse("http://127.0.0.1/").expect("base URL"),
            observer.clone(),
        );

        let result = normalize_empty_response(reqwest::StatusCode::NOT_FOUND, String::new());
        assert!(admin.observe(AdminOp::DeleteRoom, result).is_ok());
        assert!(observer.0.lock().expect("observer lock").is_empty());
    }

    #[test]
    fn admin_call_sites_have_distinct_stable_subjects() {
        for (site, subject) in [
            (AdminCallSite::WebhookTeardown, "waddle:webhook-teardown"),
            (AdminCallSite::Reconciliation, "waddle:reconciliation"),
            (AdminCallSite::SfuDrain, "waddle:sfu-drain"),
            (AdminCallSite::OwnerEndCall, "waddle:owner-end-call"),
            (AdminCallSite::OperatorEndCall, "waddle:operator-end-call"),
            (AdminCallSite::HostControl, "waddle:host-control"),
            (AdminCallSite::VoiceGrant, "waddle:voice-grant"),
            (
                AdminCallSite::AuthorizationRevoked,
                "waddle:authorization-revoked",
            ),
            (
                AdminCallSite::DepartureTeardown,
                "waddle:departure-teardown",
            ),
            (AdminCallSite::Admission, "waddle:admission"),
            (AdminCallSite::SignalingCleanup, "waddle:signaling-cleanup"),
            (AdminCallSite::CompanionProbe, "waddle:companion-probe"),
        ] {
            assert_eq!(site.subject(), subject);
        }
    }

    #[test]
    fn admin_tokens_attribute_the_call_site_without_changing_the_issuer() {
        let admin = test_admin();
        let room = CallId::try_new("room@muc.example.com").expect("call ID");

        for site in [
            AdminCallSite::WebhookTeardown,
            AdminCallSite::Reconciliation,
            AdminCallSite::SfuDrain,
            AdminCallSite::OwnerEndCall,
            AdminCallSite::OperatorEndCall,
            AdminCallSite::HostControl,
            AdminCallSite::VoiceGrant,
            AdminCallSite::AuthorizationRevoked,
            AdminCallSite::DepartureTeardown,
            AdminCallSite::Admission,
            AdminCallSite::SignalingCleanup,
        ] {
            for token in [
                admin
                    .mint_admin_token(site, &room)
                    .expect("room admin token"),
                admin
                    .mint_delete_room_token(site, &room)
                    .expect("delete room token"),
                admin.mint_list_rooms_token(site).expect("list rooms token"),
            ] {
                let claims = decode_claims(&token);
                assert_eq!(claims.iss, "test-key");
                assert_eq!(claims.sub, site.subject());
                assert_ne!(claims.sub, claims.iss);
                assert_eq!(claims.iat - claims.nbf, JWT_CLOCK_SKEW.num_seconds());
                assert_eq!(claims.exp - claims.iat, ADMIN_JWT_TTL.num_seconds());
            }
        }
    }

    #[test]
    fn teardown_targets_identify_the_reason_for_the_admin_call() {
        let identity = Identity::from_jid("alice@example.com/device".parse().expect("JID"));
        for (target, site) in [
            (
                TeardownTargetLite::RemovedParticipant {
                    identity: identity.clone(),
                    participant_sid: None,
                    cause: ParticipantRemovalCause::Moderation,
                },
                AdminCallSite::HostControl,
            ),
            (
                TeardownTargetLite::RemovedParticipant {
                    identity: identity.clone(),
                    participant_sid: None,
                    cause: ParticipantRemovalCause::AuthorizationRevoked,
                },
                AdminCallSite::AuthorizationRevoked,
            ),
            (
                TeardownTargetLite::Participant {
                    identity: identity.clone(),
                    participant_sid: None,
                },
                AdminCallSite::DepartureTeardown,
            ),
            (
                TeardownTargetLite::DisplacedParticipant {
                    identity,
                    participant_sid: None,
                },
                AdminCallSite::DepartureTeardown,
            ),
            (TeardownTargetLite::Room, AdminCallSite::DepartureTeardown),
        ] {
            assert_eq!(AdminCallSite::for_teardown(&target), site);
        }
    }

    #[test]
    fn delete_room_token_carries_create_and_auditing_grants() {
        let admin = test_admin();
        let room = CallId::try_new("room@muc.example.com".to_owned()).expect("call ID");

        let grant = decode_grant(
            &admin
                .mint_delete_room_token(AdminCallSite::DepartureTeardown, &room)
                .expect("token"),
        );

        assert_eq!(
            grant,
            serde_json::json!({
                "room": "room@muc.example.com",
                "roomAdmin": true,
                "roomCreate": true,
            })
        );
    }

    #[test]
    fn participant_operation_token_omits_create_grant() {
        let admin = test_admin();
        let room = CallId::try_new("room@muc.example.com".to_owned()).expect("call ID");

        let grant = decode_grant(
            &admin
                .mint_admin_token(AdminCallSite::HostControl, &room)
                .expect("token"),
        );

        assert_eq!(
            grant,
            serde_json::json!({
                "room": "room@muc.example.com",
                "roomAdmin": true,
            })
        );
    }

    #[test]
    fn list_rooms_token_carries_only_list_grant() {
        let admin = test_admin();

        let grant = decode_grant(
            &admin
                .mint_list_rooms_token(AdminCallSite::Reconciliation)
                .expect("token"),
        );

        assert_eq!(grant, serde_json::json!({ "roomList": true }));
    }

    #[test]
    fn admin_base_url_swaps_wss_to_https() {
        let ws = WebsocketUrl::try_new("wss://sfu.waddle.social/".parse().unwrap()).unwrap();
        let admin = admin_base_url_from_ws(&ws).unwrap();
        assert_eq!(admin.as_str(), "https://sfu.waddle.social/");
    }

    #[test]
    fn admin_base_url_swaps_ws_to_http() {
        let ws = WebsocketUrl::try_new("ws://livekit.local:7880/".parse().unwrap()).unwrap();
        let admin = admin_base_url_from_ws(&ws).unwrap();
        assert_eq!(admin.as_str(), "http://livekit.local:7880/");
    }

    #[test]
    fn admin_base_url_drops_query_and_fragment() {
        let ws = WebsocketUrl::try_new("wss://sfu.waddle.social/?x=1#y".parse().unwrap()).unwrap();
        let admin = admin_base_url_from_ws(&ws).unwrap();
        assert_eq!(admin.as_str(), "https://sfu.waddle.social/");
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        let utf8 = "héllo wörld".repeat(50);
        let out = truncate(utf8.clone(), 10);
        assert!(
            out.len() <= 10 + '…'.len_utf8(),
            "truncated string must fit within budget + ellipsis: got {}",
            out.len()
        );
        assert!(out.ends_with('…'));
        // The truncated prefix must remain valid UTF-8 (no split-char
        // panics on round-trip).
        let _: &str = out.as_str();
    }

    #[test]
    fn truncate_passes_short_strings_through_untouched() {
        let s = "short".to_string();
        assert_eq!(truncate(s.clone(), 256), s);
    }

    #[test]
    fn admin_base_url_strips_userinfo() {
        // Defensive: an operator who set
        // `LIVEKIT_WS_URL=wss://user:pass@sfu/` must not have
        // basic-auth credentials leak alongside the admin Bearer.
        let ws =
            WebsocketUrl::try_new("wss://user:pass@sfu.waddle.social/".parse().unwrap()).unwrap();
        let admin = admin_base_url_from_ws(&ws).unwrap();
        assert_eq!(admin.as_str(), "https://sfu.waddle.social/");
        assert_eq!(admin.username(), "");
        assert!(admin.password().is_none());
    }

    #[test]
    fn is_twirp_not_found_matches_canonical_envelope() {
        assert!(is_twirp_not_found(
            r#"{"code":"not_found","msg":"participant not found"}"#
        ));
    }

    #[test]
    fn participant_listing_parses_generation_attributes_without_inventing_absent_authority() {
        let generation: waddle_xmpp_core::OccupancySessionGeneration =
            "2ad5f39a-638e-4ba3-87ab-d0a9be491f5b"
                .parse()
                .expect("generation");
        let parsed: ListParticipantsResponse = serde_json::from_value(serde_json::json!({
            "participants": [
                {"identity": "alice@waddle.social/desktop", "sid": "PA_tagged", "attributes": {
                    "waddle.occupancy_generation": generation.to_string(), "display": "ignored"
                }},
                {"identity": "bob@waddle.social/mobile", "sid": "PA_untagged"}
            ]
        }))
        .expect("listing");
        assert_eq!(
            parsed.participants[0].attributes.media_generation,
            Some(generation)
        );
        assert_eq!(parsed.participants[1].attributes.media_generation, None);
        let malformed = serde_json::from_value::<ListParticipantsResponse>(serde_json::json!({
            "participants": [{"identity": "alice@waddle.social/desktop", "attributes": {
                "waddle.occupancy_generation": "not-a-generation"
            }}]
        }))
        .expect("malformed optional evidence does not invalidate the listing");
        assert_eq!(
            malformed.participants[0].attributes.media_generation, None,
            "malformed attributes provide no generation evidence"
        );
    }

    /// #1585: a listing's permission is read only when it can be trusted.
    /// Proto JSON omits a `false`, and the server may keep proto field names.
    #[test]
    fn listed_permission_is_media_access_only_when_it_says_subscribe() {
        let cases = [
            (
                r#"{"canSubscribe":true,"canPublish":true}"#,
                Some(MediaAccess::Publisher),
            ),
            (r#"{"canSubscribe":true}"#, Some(MediaAccess::Viewer)),
            (
                r#"{"can_subscribe":true,"can_publish":true}"#,
                Some(MediaAccess::Publisher),
            ),
            (
                r#"{"can_subscribe":true,"can_publish":false}"#,
                Some(MediaAccess::Viewer),
            ),
            // Nothing recognizable: not evidence that publishing is refused.
            (r#"{}"#, None),
            (r#"{"canPublish":true}"#, None),
        ];
        for (permission, expected) in cases {
            let body = format!(
                r#"{{"participants":[{{"sid":"PA_1","identity":"a@waddle.social/web","permission":{permission}}}]}}"#
            );
            let parsed: ListParticipantsResponse = serde_json::from_str(&body).expect("parses");
            let access = parsed.participants[0]
                .permission
                .and_then(ListedPermission::media_access);
            assert_eq!(access, expected, "{permission}");
        }
        let absent: ListParticipantsResponse = serde_json::from_str(
            r#"{"participants":[{"sid":"PA_1","identity":"a@waddle.social/web"}]}"#,
        )
        .expect("parses");
        assert!(absent.participants[0].permission.is_none());
    }

    #[test]
    fn list_participants_response_parses_livekit_wire_shape() {
        // Lock the LiveKit `ListParticipantsResponse` wire shape: a
        // `participants` array whose elements carry typed `identity` and
        // participant `sid` values (plus fields we ignore). Absent/empty
        // array must parse too.
        let body = r#"{"participants":[
            {"sid":"PA_1","identity":"alice@waddle.social/desktop","state":"ACTIVE"},
            {"sid":"PA_2","identity":"bob@waddle.social/mobile"}
        ]}"#;
        let parsed: ListParticipantsResponse = serde_json::from_str(body).expect("parses");
        let participants: Vec<(String, Option<ParticipantSid>)> = parsed
            .participants
            .into_iter()
            .map(|participant| (participant.identity, participant.sid))
            .collect();
        assert_eq!(
            participants,
            vec![
                (
                    "alice@waddle.social/desktop".to_string(),
                    Some(ParticipantSid::try_new("PA_1").expect("participant sid")),
                ),
                (
                    "bob@waddle.social/mobile".to_string(),
                    Some(ParticipantSid::try_new("PA_2").expect("participant sid")),
                ),
            ]
        );

        let empty: ListParticipantsResponse = serde_json::from_str(r#"{}"#).expect("empty parses");
        assert!(empty.participants.is_empty());
    }

    #[test]
    fn list_rooms_response_parses_livekit_wire_shape() {
        let body = r#"{"rooms":[
            {"name":"general@muc.waddle.social","sid":"RM_1","numParticipants":"2"},
            {"name":"empty@muc.waddle.social","numParticipants":0}
        ]}"#;
        let parsed: ListRoomsResponse<ListedRoom> = serde_json::from_str(body).expect("parses");
        assert_eq!(
            parsed.rooms,
            vec![
                ListedRoom {
                    name: ListedRoomName::classify("general@muc.waddle.social".to_owned()),
                    sid: Some(RoomSid::try_new("RM_1").expect("room sid")),
                    num_participants: Some(2),
                },
                ListedRoom {
                    name: ListedRoomName::classify("empty@muc.waddle.social".to_owned()),
                    sid: None,
                    num_participants: Some(0),
                },
            ]
        );
    }

    #[test]
    fn probe_room_inventory_accepts_only_probe_names_and_known_creation_times() {
        let body = r#"{"rooms":[
            {"name":"waddle-probe-~f3fd8debfe7d49c6ac0f8e633e0fc89a","creationTime":"1782907100"},
            {"name":"waddle-probe-~e7cb558365ec4bacbdd4b77b2f376c12","creationTime":1782907200},
            {"name":"waddle-probe-~3951a356af70451b932ae1bc2c8cacec"},
            {"name":"waddle-probe-~b7596e341e7649da87d2f5a5622600fc","creationTime":"0"},
            {"name":"waddle-probe-~foreign","creationTime":"1782907100"},
            {"name":"general@muc.waddle.social","creationTime":"1782907100"}
        ]}"#;
        let listed: ListRoomsResponse<ListedProbeRoomWire> =
            serde_json::from_str(body).expect("LiveKit ListRooms JSON");
        let probe_rooms: Vec<_> = listed
            .rooms
            .into_iter()
            .filter_map(ListedProbeRoomWire::into_probe_room)
            .map(|room| (room.name.as_str().to_owned(), room.created_at.timestamp()))
            .collect();
        assert_eq!(
            probe_rooms,
            [
                (
                    "waddle-probe-~f3fd8debfe7d49c6ac0f8e633e0fc89a".to_owned(),
                    1782907100,
                ),
                (
                    "waddle-probe-~e7cb558365ec4bacbdd4b77b2f376c12".to_owned(),
                    1782907200,
                ),
            ]
        );
    }

    #[test]
    fn list_rooms_request_and_grant_use_cluster_wide_wire_shape() {
        assert_eq!(
            serde_json::to_value(ListRoomsRequest::default()).expect("request serializes"),
            serde_json::json!({ "names": [] })
        );
        assert_eq!(
            serde_json::to_value(AdminGrant {
                room: None,
                room_admin: false,
                room_create: false,
                room_list: true,
            })
            .expect("grant serializes"),
            serde_json::json!({ "roomList": true })
        );
    }

    #[tokio::test]
    async fn mute_published_track_sends_the_exact_publication_and_skips_missing_tracks() {
        for (status, response, expected) in [
            (
                "400 Bad Request",
                r#"{"code":"not_found","msg":"track gone"}"#,
                TrackMuteOutcome::Missing,
            ),
            ("200 OK", "{}", TrackMuteOutcome::Missing),
            (
                "200 OK",
                r#"{"track":{"sid":"TR_mic","muted":true}}"#,
                TrackMuteOutcome::Applied,
            ),
        ] {
            let (admin, request) = mock_admin_request("MutePublishedTrack", status, response).await;
            let room = CallId::try_new("room@muc.example.com").expect("call");
            let identity = Identity::from_jid("bob@example.com/web".parse().expect("JID"));
            let track = TrackSid::try_new("TR_mic").expect("track");
            let outcome = admin
                .mute_published_track(AdminCallSite::HostControl, &room, &identity, &track)
                .await
                .expect("missing track is a skip");
            assert_eq!(outcome, expected, "{status} {response}");
            assert_eq!(
                request.await.expect("request task"),
                serde_json::json!({
                    "room": "room@muc.example.com",
                    "identity": "bob@example.com/web",
                    "track_sid": "TR_mic",
                    "muted": true
                })
            );
        }
    }

    #[tokio::test]
    async fn list_participants_preserves_track_types_and_proto_defaults() {
        use crate::publications::{TrackKind, TrackSource};

        let (admin, request) = mock_admin_request(
            "ListParticipants",
            "200 OK",
            r#"{"participants":[{
                "identity":"bob@example.com/web",
                "sid":"PA_bob",
                "tracks":[
                    {"sid":"TR_mic","source":"MICROPHONE"},
                    {"sid":"TR_share_audio","type":0,"source":4,"muted":true},
                    {"sid":"TR_camera","type":"VIDEO","source":"CAMERA"}
                ]
            }]}"#,
        )
        .await;
        let room = CallId::try_new("room@muc.example.com").expect("call");
        let inventory = admin
            .room_publications(AdminCallSite::HostControl, &room)
            .await
            .expect("publication inventory");
        assert_eq!(
            request.await.expect("request task"),
            serde_json::json!({"room":"room@muc.example.com"})
        );
        assert_eq!(inventory.len(), 1);
        let entry = &inventory[0];
        assert_eq!(entry.identity.as_livekit_identity(), "bob@example.com/web");
        assert_eq!(
            entry
                .tracks
                .iter()
                .map(|track| (track.sid.as_str(), track.kind, track.source, track.muted))
                .collect::<Vec<_>>(),
            [
                ("TR_mic", TrackKind::Audio, TrackSource::Microphone, false),
                (
                    "TR_share_audio",
                    TrackKind::Audio,
                    TrackSource::ScreenShareAudio,
                    true
                ),
                ("TR_camera", TrackKind::Video, TrackSource::Camera, false),
            ]
        );
        let voice = entry
            .tracks
            .iter()
            .filter(|track| track.is_voice())
            .map(|track| track.sid.as_str())
            .collect::<Vec<_>>();
        assert_eq!(voice, ["TR_mic"]);
    }

    #[tokio::test]
    async fn failed_publication_listing_is_observed_separately_from_occupancy() {
        let (mut admin, request) =
            mock_admin_request("ListParticipants", "503 Service Unavailable", "{}").await;
        let observer = Arc::new(RecordingObserver::default());
        admin.observer = observer.clone();
        let call = CallId::try_new("room@muc.example.com").expect("call");
        let result = admin
            .room_publications(AdminCallSite::HostControl, &call)
            .await;
        assert!(matches!(
            result,
            Err(SfuError::AdminCallFailed { status: 503, .. })
        ));
        request.await.expect("request task");

        let observed = observer.0.lock().expect("observer lock");
        assert_eq!(observed.as_slice(), &[AdminOp::RoomPublications]);
    }

    async fn mock_admin_request(
        method: &'static str,
        status: &'static str,
        response: &'static str,
    ) -> (
        ReqwestLiveKitAdmin,
        tokio::task::JoinHandle<serde_json::Value>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener");
        let address = listener.local_addr().expect("test address");
        let request = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("admin connection");
            let mut bytes = Vec::new();
            let (body_start, body_length) = loop {
                let mut chunk = [0_u8; 1024];
                let read = stream.read(&mut chunk).await.expect("request bytes");
                assert!(read > 0, "request must include headers and JSON body");
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    let headers = std::str::from_utf8(&bytes[..end]).expect("headers");
                    assert!(
                        headers.starts_with(&format!("POST /twirp/livekit.RoomService/{method} "))
                    );
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().expect("body length"))
                        })
                        .expect("content length");
                    break (end + 4, length);
                }
            };
            while bytes.len() < body_start + body_length {
                let mut chunk = [0_u8; 1024];
                let read = stream.read(&mut chunk).await.expect("request body");
                assert!(read > 0, "complete request body");
                bytes.extend_from_slice(&chunk[..read]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&bytes[body_start..body_start + body_length])
                    .expect("request JSON");
            stream.write_all(format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(), response,
            ).as_bytes()).await.expect("response");
            body
        });
        let mut admin = test_admin();
        admin.base_url = Url::parse(&format!("http://{address}/")).expect("test URL");
        (admin, request)
    }

    #[tokio::test]
    async fn lookup_room_sends_a_names_filter_and_selects_the_exact_returned_room() {
        let (admin, request) = mock_admin_request(
            "ListRooms",
            "200 OK",
            r#"{"rooms":[{"name":"other@muc.example.com","sid":"RM_other"},{"name":"wanted@muc.example.com","sid":"RM_wanted"}]}"#,
        ).await;
        let room = CallId::try_new("wanted@muc.example.com").expect("call");
        let found = admin
            .lookup_room(AdminCallSite::Admission, &room)
            .await
            .expect("lookup")
            .expect("wanted room");
        assert_eq!(found.name.as_waddle(), Some(&room));
        assert_eq!(found.sid, Some(RoomSid::try_new("RM_wanted").expect("SID")));
        assert_eq!(
            request.await.expect("request task"),
            serde_json::json!({ "names": ["wanted@muc.example.com"] })
        );
    }

    #[test]
    fn caption_probe_matches_only_the_joined_agent_for_the_configured_worker() {
        let worker = CaptionWorkerName::new("caption-worker").expect("worker name");
        let response: ProbeParticipantsResponse = serde_json::from_value(serde_json::json!({
            "participants": [
                { "kind": "STANDARD", "state": "JOINED", "attributes": { "lk.agent_name": "caption-worker" } },
                { "kind": "AGENT", "state": "JOINING", "attributes": { "lk.agent_name": "caption-worker" } },
                { "kind": "AGENT", "state": "DISCONNECTED", "attributes": { "lk.agent_name": "caption-worker" } },
                { "kind": "AGENT", "state": "ACTIVE", "attributes": { "lk.agent_name": "" } },
                { "kind": "AGENT", "state": "ACTIVE" },
                { "kind": "AGENT", "state": "JOINED", "attributes": { "lk.agent_name": "caption-worker" } },
                { "kind": "AGENT", "state": "ACTIVE", "attributes": { "lk.agent_name": "caption-worker" } }
            ]
        })).expect("LiveKit ListParticipants JSON");
        let matches: Vec<_> = response
            .participants
            .iter()
            .map(|p| p.joined_as(&worker))
            .collect();
        assert_eq!(matches, [false, false, false, false, false, true, true]);
    }

    #[test]
    fn update_participant_request_serializes_livekit_wire_shape() {
        // Pin the Twirp `UpdateParticipant` body: addressing pair plus
        // a camelCase `permission` message, no other fields (absent
        // `metadata`/`name` mean "leave unchanged" on LiveKit's side).
        let body = UpdateParticipantRequest {
            room: "room@muc.example.com".to_string(),
            identity: "bob@example.com/web".to_string(),
            permission: ParticipantPermission::from_capabilities(
                MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted),
            ),
        };
        let json = serde_json::to_value(&body).expect("serializes");
        assert_eq!(
            json,
            serde_json::json!({
                "room": "room@muc.example.com",
                "identity": "bob@example.com/web",
                "permission": {
                    "canSubscribe": true,
                    "canPublish": false,
                    "canPublishData": false,
                    "canUpdateMetadata": false,
                }
            })
        );
    }

    #[test]
    fn is_twirp_not_found_does_not_match_other_codes() {
        // Permission failures, validation errors, etc. that mention
        // "not found" in their `msg` must NOT be swallowed as
        // idempotent successes.
        assert!(!is_twirp_not_found(
            r#"{"code":"permission_denied","msg":"identity not found in this room"}"#
        ));
        assert!(!is_twirp_not_found(r#"{"code":"invalid_argument"}"#));
        assert!(!is_twirp_not_found(""));
        assert!(!is_twirp_not_found("not_found"));
    }
}
