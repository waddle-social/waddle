//! Call-scope typed values: [`CallId`], [`Identity`], SIDs,
//! [`MediaCapabilities`], and teardown dispositions.
//!
//! These types are the boundary between the XMPP layer and the SFU
//! bridge. The XMPP layer only ever sees these; LiveKit-specific
//! representations live in [`crate::token`] and [`crate::livekit`].

use crate::revocation::JtiHash;
use crate::UnboundOccupantPolicy;
use jid::FullJid;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use waddle_xmpp_core::types::Voice;
use waddle_xmpp_core::OccupancySessionGeneration;

use crate::error::SfuError;

const MAX_SID_LEN: usize = 256;

/// Opaque LiveKit room name. For 1:1 calls this is the Jingle `sid`
/// (scoped by the initiator's bare JID, see `scoped_call_id`); for
/// MUC group calls it is the MUC room JID itself, as set by the
/// XEP-0272 Muji branch of the Jingle handler — every occupant who
/// joins the call lands in the SAME LiveKit room because the Muji
/// `<jingle/>` carries `<muji room='…'/>` and the room JID maps
/// directly onto the SFU `CallId`.
///
/// LiveKit accepts arbitrary UTF-8 room names but Waddle constrains
/// them to a printable ASCII subset (alphanumerics + `-`, `_`, `:`)
/// to keep them safe to embed in stanzas and URLs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct CallId(String);

impl CallId {
    pub fn try_new(value: impl Into<String>) -> Result<Self, SfuError> {
        let value = value.into();
        if value.is_empty() || value.len() > 256 {
            return Err(SfuError::InvalidCallId(value));
        }
        let valid = value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.' | '@'));
        if !valid {
            return Err(SfuError::InvalidCallId(value));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CallId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Durable identity of one accepted call incarnation. Unlike [`CallId`],
/// which is a reusable room name, this identity must never name another
/// call after the first one ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CallBindingId(uuid::Uuid);

impl CallBindingId {
    pub const fn from_uuid(id: uuid::Uuid) -> Self {
        Self(id)
    }

    pub const fn as_uuid(self) -> uuid::Uuid {
        self.0
    }
}

impl std::fmt::Display for CallBindingId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Opaque signaling-session identifier bound to one participant
/// registration (#1608). For Muji group calls this is the Jingle
/// `sid` the occupant's `session-initiate` carried; a later
/// `session-terminate` whose sid does not match the stored binding is
/// stale (it belongs to a previous call incarnation in the same room)
/// and must not tear the current registration down.
///
/// The value is an opaque client-chosen token; the only constraints
/// are non-blankness (a whitespace-only sid is semantically empty and
/// must not become an authoritative binding) and a length cap so a
/// crafted sid cannot balloon registry memory.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionBinding(String);

impl SessionBinding {
    pub fn try_new(value: impl Into<String>) -> Result<Self, SfuError> {
        let value = value.into();
        if value.trim().is_empty() || value.len() > MAX_SID_LEN {
            return Err(SfuError::InvalidSessionBinding);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Opaque LiveKit room sid. Distinct from [`CallId`]: LiveKit reuses a
/// room's human name forever, but each concrete room incarnation gets
/// a fresh sid.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RoomSid(String);

impl RoomSid {
    pub fn try_new(value: impl Into<String>) -> Result<Self, SfuError> {
        let value = value.into();
        if !is_valid_printable_ascii_sid(&value) {
            return Err(SfuError::InvalidRoomSid);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Serialize for RoomSid {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RoomSid {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_new(value).map_err(de::Error::custom)
    }
}

impl std::fmt::Display for RoomSid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Opaque LiveKit participant sid for one participant incarnation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ParticipantSid(String);

impl ParticipantSid {
    pub fn try_new(value: impl Into<String>) -> Result<Self, SfuError> {
        let value = value.into();
        if !is_valid_printable_ascii_sid(&value) {
            return Err(SfuError::InvalidParticipantSid);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Serialize for ParticipantSid {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ParticipantSid {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_new(value).map_err(de::Error::custom)
    }
}

impl std::fmt::Display for ParticipantSid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Opaque LiveKit SID for one published track.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct TrackSid(String);

impl TrackSid {
    pub fn try_new(value: impl Into<String>) -> Result<Self, SfuError> {
        Self::try_from(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TrackSid {
    type Error = SfuError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !is_valid_printable_ascii_sid(&value) {
            return Err(SfuError::InvalidTrackSid);
        }
        Ok(Self(value))
    }
}

/// Monotonically increasing generation for one [`CallId`]'s concrete
/// room incarnations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CallGeneration(u64);

impl CallGeneration {
    pub(crate) fn new(value: u64) -> Self {
        Self(value)
    }

    pub fn as_u64(&self) -> u64 {
        self.0
    }

    /// Decode a persisted generation. Zero is reserved for no value;
    /// producers that do not know a generation must use `Option::None`.
    pub fn try_from_u64(value: u64) -> Result<Self, SfuError> {
        if value == 0 {
            return Err(SfuError::InvalidCallGeneration);
        }
        Ok(Self(value))
    }
}

impl TryFrom<u64> for CallGeneration {
    type Error = SfuError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::try_from_u64(value)
    }
}

/// Durable-teardown payload emitted by the synchronous SFU hot path.
///
/// This deliberately contains only typed call-domain values. Persistence and
/// retry policy belong to the consuming server crate.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CallTeardownIntentLite {
    pub call_id: CallId,
    /// Durable incarnation captured when the work was created.
    pub binding_id: Option<CallBindingId>,
    pub target: TeardownTargetLite,
    pub generation: Option<CallGeneration>,
    pub room_sid: Option<RoomSid>,
    pub occupant_session: Option<OccupancySessionGeneration>,
    /// What the executor does with a registration that has NO occupant
    /// generation (restored by a webhook/reconcile after a restart) when
    /// `occupant_session` is `Some` (#1703): `TearDown` for an intent minted
    /// by a CONFIRMED departure (the room actor removed the session or the
    /// live connection asked), `Keep` for stale/unconfirmed cleanup.
    pub unbound_occupant: UnboundOccupantPolicy,
    /// The signaling session whose terminate produced this intent
    /// (#1608): the executor re-checks it against the live
    /// registration's binding immediately before the destructive
    /// admin call, so a drain racing a rebind cannot eject a newer
    /// session the earlier fence read missed. `None` = no session
    /// evidence; only the generation/SID fences apply.
    pub session: Option<SessionBinding>,
}

/// Explicit authorization decision which removed a participant, rather than
/// media cleanup following a voluntary departure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParticipantRemovalCause {
    Moderation,
    AuthorizationRevoked,
    /// The provider observed this exact SID using a join credential that
    /// was revoked or that the call, since locked, no longer accepts.
    ObservedRevokedCredential,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TeardownTargetLite {
    /// Retire an observed media incarnation without departing its successor.
    DisplacedParticipant {
        identity: Identity,
        /// A missing SID is resolved from trusted provider generation evidence;
        /// the enclosing intent must then carry `occupant_session`.
        participant_sid: Option<ParticipantSid>,
    },
    Participant {
        identity: Identity,
        participant_sid: Option<ParticipantSid>,
    },
    RemovedParticipant {
        identity: Identity,
        participant_sid: Option<ParticipantSid>,
        cause: ParticipantRemovalCause,
    },
    Room,
}

impl std::fmt::Display for CallGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// SIDs observed on a webhook/admin event. Presence of either sid is
/// optional so callers can remain backward-compatible with older
/// envelopes and call sites that do not yet propagate them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ObservedCallSids {
    /// Durable binding credential echoed by the provider.
    pub binding_id: Option<CallBindingId>,
    pub room_sid: Option<RoomSid>,
    pub participant_sid: Option<ParticipantSid>,
    /// Provider-observed media generation, never MUC occupancy authority.
    pub media_generation: Option<OccupancySessionGeneration>,
    /// The provider event time, when known. Orders joins against learned
    /// SIDs. Local departure processing can use the first delivery time
    /// to keep the mint cutoff stable on retries.
    pub observed_event_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl ObservedCallSids {
    pub fn new(room_sid: Option<RoomSid>, participant_sid: Option<ParticipantSid>) -> Self {
        Self {
            room_sid,
            participant_sid,
            binding_id: None,
            media_generation: None,
            observed_event_at: None,
        }
    }

    pub fn none() -> Self {
        Self {
            room_sid: None,
            participant_sid: None,
            binding_id: None,
            media_generation: None,
            observed_event_at: None,
        }
    }
}

/// Signed token attributes echoed by authenticated LiveKit observations.
/// This evidence names the media credential's generation; it cannot authorize
/// an XMPP room occupancy or replace the room owner's generation checks.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParticipantAttributes {
    #[serde(
        default,
        rename = "waddle.jti_hash",
        deserialize_with = "deserialize_jti_hash",
        skip_serializing_if = "Option::is_none"
    )]
    pub jti_hash: Option<JtiHash>,
    #[serde(
        default,
        rename = "waddle.call_binding_id",
        deserialize_with = "deserialize_call_binding_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub binding_id: Option<CallBindingId>,
    #[serde(
        default,
        rename = "waddle.occupancy_generation",
        deserialize_with = "deserialize_media_generation",
        skip_serializing_if = "Option::is_none"
    )]
    pub media_generation: Option<OccupancySessionGeneration>,
}

fn deserialize_jti_hash<'de, D>(deserializer: D) -> Result<Option<JtiHash>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().and_then(JtiHash::parse))
}

fn deserialize_call_binding_id<'de, D>(deserializer: D) -> Result<Option<CallBindingId>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .map(CallBindingId::from_uuid))
}

fn deserialize_media_generation<'de, D>(
    deserializer: D,
) -> Result<Option<OccupancySessionGeneration>, D::Error>
where
    D: Deserializer<'de>,
{
    // An unknown attribute is missing evidence, not an invalid departure.
    // Consume its whole value so malformed metadata cannot discard a verified
    // event or manufacture an occupancy generation.
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().and_then(|value| value.parse().ok()))
}

/// LiveKit participant identity. Always derived from a real
/// [`FullJid`] so participant ↔ JID is a 1:1 mapping in the issued
/// JWT's `sub` claim.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Identity(FullJid);

impl Identity {
    pub fn from_jid(jid: FullJid) -> Self {
        Self(jid)
    }

    pub fn as_jid(&self) -> &FullJid {
        &self.0
    }

    /// Stringified form used as the LiveKit participant identity and
    /// as the second segment of the TURN time-limited username.
    pub fn as_livekit_identity(&self) -> String {
        self.0.to_string()
    }
}

/// Per-participant grants. Translated 1:1 into the LiveKit `video`
/// grant in the issued JWT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaCapabilities {
    pub can_publish: bool,
    pub can_subscribe: bool,
    /// `false` by default after #1449 defect 10: LiveKit's data
    /// channel bypasses the XMPP-layer blocklist, archiving, and
    /// moderation controls. Re-enable only with a reviewed,
    /// protocol-level justification.
    pub can_publish_data: bool,
}

impl MediaCapabilities {
    pub fn direct_call_peer() -> Self {
        Self {
            can_publish: true,
            can_subscribe: true,
            can_publish_data: false,
        }
    }

    pub fn from_muc_voice(voice: Voice) -> Self {
        // XEP-0045 §7.5 gates both media-publish and text-send on the
        // same `Role::voice` predicate. The SFU bridge only maps the
        // media half here; the XMPP layer continues to enforce the text
        // half separately, so both surfaces stay aligned on one source
        // of truth for "voiced occupant".
        match voice {
            Voice::Voiced => Self {
                can_publish: true,
                can_subscribe: true,
                can_publish_data: false,
            },
            Voice::Muted => Self::listen_only(),
        }
    }

    pub fn listen_only() -> Self {
        Self {
            can_publish: false,
            can_subscribe: true,
            can_publish_data: false,
        }
    }

    pub fn is_listen_only(&self) -> bool {
        !self.can_publish
    }

    pub fn media_access(&self) -> MediaAccess {
        if self.can_publish {
            MediaAccess::Publisher
        } else {
            MediaAccess::Viewer
        }
    }
}

/// Whether a call participant may publish media or only receive it.
///
/// This is the participant's media grant, not who they are: a `Viewer` is
/// unrelated to the XEP-0045 visitor role as such (a visitor of an
/// unmoderated room publishes) and to an account visiting from another
/// tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaAccess {
    Publisher,
    Viewer,
}

impl MediaAccess {
    pub const ALL: [Self; 2] = [Self::Publisher, Self::Viewer];

    /// The stable name used in audit records, storage and metric labels.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Publisher => "publisher",
            Self::Viewer => "viewer",
        }
    }
}

/// The registered participants of one call, by [`MediaAccess`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MediaAccessCounts {
    pub publishers: usize,
    pub viewers: usize,
}

/// Result of [`crate::SfuService::unregister_call_participant`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallState {
    Active { remaining: usize },
    Ended,
}

/// Result of a session-scoped teardown (#1608): either the teardown
/// ran (with its ordinary [`TeardownDisposition`]) or the presented
/// signaling-session identifier did not match the stored binding and
/// NOTHING was mutated — no registry removal, no JWT revocation, no
/// SFU-side eviction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionScopedTeardown {
    Applied(TeardownDisposition),
    SessionMismatch,
}

/// Result of a teardown path guarded by observed LiveKit sids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeardownDisposition {
    Applied(CallState),
    StaleSid,
    /// Explicit removal found no local registration and scheduled no teardown.
    UntrackedParticipant,
    /// The caller must await this receipt before acknowledging a hangup.
    Pending(TeardownReceipt),
}

/// Neither an in-memory handoff nor a dropped writer is a durable hangup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeardownResolution {
    Applied(CallState),
    Superseded,
    Abandoned,
}

#[derive(Debug, Clone)]
pub struct TeardownReceipt(pub(crate) tokio::sync::watch::Receiver<Option<TeardownResolution>>);

impl PartialEq for TeardownReceipt {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Eq for TeardownReceipt {}

impl TeardownReceipt {
    pub async fn wait(mut self) -> TeardownResolution {
        self.0
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|result| *result)
            .unwrap_or(TeardownResolution::Abandoned)
    }
}

/// Result of non-destructive SID observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidObservationDisposition {
    Applied,
    /// A join named a different LiveKit room incarnation than the
    /// registry currently stores. Reconciliation must rotate the room
    /// fence before the delivery can be applied safely.
    RoomRotationPending,
    StaleSid,
}

/// Direction of an observed SID-bearing event. Join-side observations
/// may advance the stored participant SID within the same room
/// incarnation; leave-side observations must treat such mismatches as
/// stale and avoid tearing down the current participant incarnation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidObservationDirection {
    Join,
    Leave,
}

fn is_valid_printable_ascii_sid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SID_LEN
        && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_grant_table() {
        let voiced = MediaCapabilities::from_muc_voice(Voice::Voiced);
        assert!(voiced.can_publish && voiced.can_subscribe);
        assert!(!voiced.can_publish_data);
        assert!(!voiced.is_listen_only());

        let muted = MediaCapabilities::from_muc_voice(Voice::Muted);
        assert!(!muted.can_publish);
        assert!(!muted.can_publish_data);
        assert!(muted.can_subscribe, "an occupant without voice may listen");
        assert!(muted.is_listen_only());
        assert_eq!(muted, MediaCapabilities::listen_only());
        assert_eq!(voiced.media_access(), MediaAccess::Publisher);
        assert_eq!(muted.media_access(), MediaAccess::Viewer);
        for access in MediaAccess::ALL {
            assert_eq!(
                serde_json::to_value(access).expect("serialize"),
                serde_json::Value::from(access.as_str())
            );
        }
    }

    #[test]
    fn direct_call_peers_get_media_grants_without_data_publish() {
        let caps = MediaCapabilities::direct_call_peer();
        assert!(caps.can_publish && caps.can_subscribe);
        assert!(!caps.can_publish_data);
        assert!(!caps.is_listen_only());
    }

    #[test]
    fn room_sid_requires_printable_ascii() {
        assert!(RoomSid::try_new("RM_123").is_ok());
        assert!(matches!(
            RoomSid::try_new(""),
            Err(SfuError::InvalidRoomSid)
        ));
        assert!(matches!(
            RoomSid::try_new("RM_\n123"),
            Err(SfuError::InvalidRoomSid)
        ));
        assert!(
            RoomSid::try_new("RM 123").is_ok(),
            "space is printable ASCII"
        );
    }

    #[test]
    fn participant_sid_requires_printable_ascii() {
        assert!(ParticipantSid::try_new("PA_123").is_ok());
        assert!(matches!(
            ParticipantSid::try_new("π"),
            Err(SfuError::InvalidParticipantSid)
        ));
    }

    #[test]
    fn provider_binding_attribute_roundtrips_and_malformed_values_are_missing_evidence() {
        let binding_id = CallBindingId::from_uuid(uuid::Uuid::new_v4());
        let attributes = ParticipantAttributes {
            binding_id: Some(binding_id),
            ..ParticipantAttributes::default()
        };
        let encoded = serde_json::to_value(&attributes).expect("encode binding");
        assert_eq!(
            encoded["waddle.call_binding_id"].as_str(),
            Some(binding_id.to_string().as_str())
        );
        assert_eq!(
            serde_json::from_value::<ParticipantAttributes>(encoded).expect("decode binding"),
            attributes
        );
        for value in [
            serde_json::Value::Null,
            serde_json::json!(123),
            serde_json::json!("not-uuid"),
            serde_json::json!({"unexpected": true}),
        ] {
            let decoded: ParticipantAttributes =
                serde_json::from_value(serde_json::json!({"waddle.call_binding_id": value}))
                    .expect("ignore malformed binding");
            assert_eq!(decoded.binding_id, None);
        }
    }

    #[test]
    fn persisted_generation_rejects_zero_sentinel() {
        assert!(matches!(
            CallGeneration::try_from_u64(0),
            Err(SfuError::InvalidCallGeneration)
        ));
        assert_eq!(
            CallGeneration::try_from_u64(7)
                .expect("positive generation")
                .as_u64(),
            7
        );
    }
}
