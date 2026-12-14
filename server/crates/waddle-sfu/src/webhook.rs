//! LiveKit webhook ingestion: typed event payloads and signature
//! verification.
//!
//! LiveKit's webhook signing scheme (per the canonical docs at
//! <https://docs.livekit.io/home/server/webhooks/>) is a JWT carried in
//! the `Authorization` header, signed with HS256 using the API secret.
//! The JWT's payload includes a `sha256` claim that is the
//! base64-encoded SHA-256 digest of the raw request body. To accept a
//! webhook, the receiver MUST:
//!
//! 1. Verify the JWT signature with HS256 against the shared secret.
//! 2. Recompute SHA-256 over the raw body bytes and base64-encode the
//!    digest.
//! 3. Constant-time compare the recomputed digest against the JWT's
//!    `sha256` claim. A signature that matches a body the receiver
//!    didn't see is a replay attempt and MUST be rejected.
//! 4. Reject events outside the JWT's lifetime window (`iat`/`exp`).
//!
//! This module exposes [`verify_webhook_signature`] which performs
//! steps 1–4 and returns the parsed [`LiveKitWebhookEvent`] on success.
//! Replay-by-event-id is the caller's responsibility (a small bounded
//! `seen_event_ids` LRU at the HTTP handler is the canonical place).

use base64::engine::general_purpose::STANDARD as Base64Standard;
use base64::Engine;
use jsonwebtoken::{decode, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::call::ParticipantAttributes;
use crate::config::{ApiKey, ApiSecret};
use crate::{CallId, ParticipantSid, ProbeRoomName, RoomSid};

/// Snapshot of one configured webhook signer. An untrusted JWT issuer can
/// select a candidate, but only a valid signature and body hash authenticate
/// this provider. The immutable scope follows a dedicated SFU through drain.
#[derive(Debug, Clone)]
pub struct WebhookSigner {
    pub secret: ApiSecret,
    pub scope: Option<crate::CallTenantScope>,
    pub endpoint: crate::WebsocketUrl,
}

impl WebhookSigner {
    pub fn same_provider(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.endpoint == other.endpoint
            && bool::from(self.secret.as_bytes().ct_eq(other.secret.as_bytes()))
    }
}

/// Errors that arise while verifying a LiveKit webhook delivery.
///
/// Surfaces all of them with explicit variants so the HTTP handler
/// can map each to the right response code (400 for malformed,
/// 401 for signature/body mismatch, 408/410 for time-window failure)
/// without losing the why-it-failed signal in logs.
#[derive(Debug, Error)]
pub enum WebhookVerifyError {
    #[error("missing Authorization header on LiveKit webhook")]
    MissingAuthorization,

    #[error("malformed Authorization header")]
    MalformedAuthorization,

    #[error("LiveKit webhook JWT failed signature or claim validation")]
    Jwt(#[source] jsonwebtoken::errors::Error),

    #[error("LiveKit webhook JWT did not carry a sha256 body-hash claim")]
    MissingBodyHash,

    #[error("LiveKit webhook JWT body-hash claim did not match the request body")]
    BodyHashMismatch,

    #[error("LiveKit webhook body failed to parse as JSON event payload")]
    BodyJson(#[source] serde_json::Error),
}

/// JWT claims LiveKit signs with the API secret. Only the fields the
/// verifier actually consumes are typed; LiveKit may add others
/// (`exp`/`iat`/`nbf` are validated by `jsonwebtoken` and don't need
/// dedicated fields here).
#[derive(Debug, Deserialize)]
struct WebhookClaims {
    /// Base64-encoded SHA-256 of the request body. Mandatory per the
    /// LiveKit signing spec.
    sha256: Option<String>,
}

/// Verify a LiveKit webhook delivery and return the parsed event.
///
/// `auth_header` is the value of the `Authorization` request header.
/// `body` is the *raw* request body bytes — re-encoded JSON would not
/// match the hash claim. The handler MUST capture the body before
/// any framework deserialization that might re-stringify it.
pub fn verify_webhook_signature(
    secret: &ApiSecret,
    auth_header: Option<&str>,
    body: &[u8],
) -> Result<LiveKitWebhookEvent, WebhookVerifyError> {
    let token = webhook_token(auth_header)?;

    let mut validation = Validation::new(jsonwebtoken::Algorithm::HS256);
    // The endpoint requires an issuer before choosing a secret.
    // `exp` must also be present: `validate_exp` only
    // checks the claim when it exists, and a signed token without
    // `exp` would otherwise verify forever (unbounded replay window).
    validation.required_spec_claims = HashSet::from(["exp".to_owned()]);
    validation.validate_exp = true;
    validation.validate_nbf = true;
    // `leeway` is in seconds; allow a small clock-skew window so a
    // few-second drift between LK and our host doesn't bounce
    // legitimate deliveries.
    validation.leeway = 30;

    let key = DecodingKey::from_secret(secret.as_bytes());
    let data =
        decode::<WebhookClaims>(token, &key, &validation).map_err(WebhookVerifyError::Jwt)?;
    let claimed = data
        .claims
        .sha256
        .ok_or(WebhookVerifyError::MissingBodyHash)?;

    let mut hasher = Sha256::new();
    hasher.update(body);
    let digest = hasher.finalize();
    let computed = Base64Standard.encode(digest);

    // Constant-time compare to avoid timing oracles on the body hash.
    // `subtle::ConstantTimeEq` returns false for mismatched lengths
    // without a length-leaking early exit, so the comparison is
    // genuinely fixed-time across both equal- and unequal-length
    // inputs — robust even if LK ever switches to a non-base64 digest
    // shape that changes the byte length.
    if claimed.as_bytes().ct_eq(computed.as_bytes()).unwrap_u8() == 0 {
        return Err(WebhookVerifyError::BodyHashMismatch);
    }

    // Missing room names on any event have no tenant. Inspect the verified
    // addressing projection first, including informational service events
    // whose room may be absent from the top-level envelope.
    let address: WebhookAddress =
        serde_json::from_slice(body).map_err(WebhookVerifyError::BodyJson)?;
    let room = match address.event.as_str() {
        name if name.starts_with("egress_") => address.egress_info.and_then(|info| info.room_name),
        name if name.starts_with("ingress_") => {
            address.ingress_info.and_then(|info| info.room_name)
        }
        _ => address.room.and_then(|room| room.name),
    };
    let Some(room) = room.filter(|room| !room.is_empty()) else {
        return Ok(LiveKitWebhookEvent::Other);
    };
    match serde_json::from_slice(body).map_err(WebhookVerifyError::BodyJson)? {
        LiveKitWebhookEvent::Other => Ok(LiveKitWebhookEvent::Informational {
            id: address.id,
            room: WebhookRoom::from(room),
            service: address.event.starts_with("egress_") || address.event.starts_with("ingress_"),
        }),
        typed => Ok(typed),
    }
}

/// Check the authorization header's shape before looking up a signing key.
/// This does not authenticate the request: signature and body verification
/// must still follow using the selected secret.
pub fn validate_webhook_authorization_header(
    auth_header: Option<&str>,
) -> Result<(), WebhookVerifyError> {
    webhook_token(auth_header).map(|_| ())
}

fn webhook_token(auth_header: Option<&str>) -> Result<&str, WebhookVerifyError> {
    let raw = auth_header.ok_or(WebhookVerifyError::MissingAuthorization)?;
    let token = strip_bearer(raw).ok_or(WebhookVerifyError::MalformedAuthorization)?;
    // A signed compact JWT has three nonempty base64url segments. Reject
    // malformed headers before consulting any call routing or storage.
    let mut segments = token.split('.');
    let valid = (0..3).all(|_| {
        segments.next().is_some_and(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
    }) && segments.next().is_none();
    if !valid {
        return Err(WebhookVerifyError::MalformedAuthorization);
    }
    Ok(token)
}

/// Read only the JWT issuer as an untrusted key lookup hint. Signature
/// verification uses this same compact token, before any body is decoded.
/// A typed projection rejects repeated issuer fields and non-string values.
pub fn webhook_issuer(auth_header: Option<&str>) -> Result<ApiKey, WebhookVerifyError> {
    #[derive(Deserialize)]
    struct Issuer {
        iss: String,
    }
    let claims = webhook_token(auth_header)?
        .split('.')
        .nth(1)
        .ok_or(WebhookVerifyError::MalformedAuthorization)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims)
        .map_err(|_| WebhookVerifyError::MalformedAuthorization)?;
    let issuer: Issuer =
        serde_json::from_slice(&bytes).map_err(|_| WebhookVerifyError::MalformedAuthorization)?;
    if issuer.iss.trim().is_empty() {
        return Err(WebhookVerifyError::MalformedAuthorization);
    }
    Ok(ApiKey::new(issuer.iss))
}

fn strip_bearer(header: &str) -> Option<&str> {
    let trimmed = header.trim();
    if let Some(rest) = trimmed.strip_prefix("Bearer ") {
        return Some(rest.trim());
    }
    if let Some(rest) = trimmed.strip_prefix("bearer ") {
        return Some(rest.trim());
    }
    // LiveKit's own SDKs send the bare JWT without a `Bearer ` prefix
    // in older versions; accept that form too.
    if !trimmed.is_empty() && !trimmed.contains(' ') {
        return Some(trimmed);
    }
    None
}

#[derive(Deserialize)]
struct WebhookAddress {
    event: String,
    id: Option<String>,
    room: Option<RoomAddress>,
    #[serde(rename = "egressInfo", alias = "egress_info")]
    egress_info: Option<ServiceAddress>,
    #[serde(rename = "ingressInfo", alias = "ingress_info")]
    ingress_info: Option<ServiceAddress>,
}

#[derive(Deserialize)]
struct RoomAddress {
    name: Option<String>,
}

#[derive(Deserialize)]
struct ServiceAddress {
    #[serde(rename = "roomName", alias = "room_name")]
    room_name: Option<String>,
}

/// An authenticated delivery can name a call, a reserved companion probe,
/// or a foreign name outside both namespaces. Discard invalid text at decode
/// time so the receiver can still count and acknowledge it without routing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "String", untagged)]
pub enum WebhookRoom {
    Call(CallId),
    Probe(ProbeRoomName),
    Invalid,
}

impl From<String> for WebhookRoom {
    fn from(name: String) -> Self {
        if let Ok(id) = CallId::try_new(name.as_str()) {
            return Self::Call(id);
        }
        ProbeRoomName::parse(name).map_or(Self::Invalid, Self::Probe)
    }
}

/// Typed projection of LiveKit's documented webhook payloads.
///
/// LiveKit sends an envelope with `event` discriminator plus
/// event-specific `room` / `participant` / `track` / `egress_info`
/// children. Only the variants Waddle actually reacts to carry typed
/// data; the rest are caught by [`LiveKitWebhookEvent::Other`] so an
/// unrecognised future event type does not fail signature-verified
/// deliveries.
///
/// All variants also expose the envelope-level `id` (per LK docs:
/// "a unique identifier for the event, useful for deduplication") so
/// the HTTP handler can keep a bounded `seen_event_ids` LRU and drop
/// the up-to-five-times retried duplicates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event")]
pub enum LiveKitWebhookEvent {
    /// A participant has connected and reached the `active` state.
    /// Used to confirm presence; Waddle's existing
    /// `register_call_participant` already runs on the Jingle initiate
    /// path, so this is informational.
    #[serde(rename = "participant_joined")]
    ParticipantJoined(ParticipantEnvelope),

    /// A participant has left the room and LiveKit has completed
    /// cleanup. Source of truth for "this participant is no longer
    /// in the call." Drives the chat-side Muji presence clear via the
    /// HTTP handler → MUC room actor path.
    #[serde(rename = "participant_left")]
    ParticipantLeft(ParticipantEnvelope),

    /// A participant's signal channel reached `active` but the media
    /// connection later failed. Treated identically to
    /// [`Self::ParticipantLeft`] for the purposes of presence cleanup.
    #[serde(rename = "participant_connection_aborted")]
    ParticipantConnectionAborted(ParticipantEnvelope),

    /// The room has been closed by LiveKit (last participant left
    /// past the empty-room timeout, or an explicit `room.close()`).
    /// Cleans the SFU registry for the whole call and clears any
    /// surviving Muji presence in the corresponding MUC.
    #[serde(rename = "room_finished")]
    RoomFinished(RoomEnvelope),

    /// A verified informational delivery that names a room. Preserve its
    /// event id in the same tenant ledger as participant lifecycle events.
    #[serde(skip)]
    Informational {
        id: Option<String>,
        room: WebhookRoom,
        /// Only service events may arrive after a room has closed.
        service: bool,
    },

    /// No typed event. An addressed delivery becomes `Informational` after
    /// verification, while a roomless event remains `Other`.
    #[serde(other)]
    Other,
}

impl LiveKitWebhookEvent {
    /// The authenticated room reference, independent of the event's wire shape.
    pub fn room(&self) -> Option<&WebhookRoom> {
        match self {
            Self::ParticipantJoined(env)
            | Self::ParticipantLeft(env)
            | Self::ParticipantConnectionAborted(env) => Some(&env.room.name),
            Self::RoomFinished(env) => Some(&env.room.name),
            Self::Informational { room, .. } => Some(room),
            Self::Other => None,
        }
    }

    /// Envelope-level unique event id, used for deduplication of the
    /// up-to-5 LiveKit retries per delivery. `None` for events we
    /// don't react to (their envelopes weren't typed).
    pub fn event_id(&self) -> Option<&str> {
        match self {
            Self::ParticipantJoined(env)
            | Self::ParticipantLeft(env)
            | Self::ParticipantConnectionAborted(env) => env.id.as_deref(),
            Self::RoomFinished(env) => env.id.as_deref(),
            Self::Informational { id, .. } => id.as_deref(),
            Self::Other => None,
        }
    }
}

/// Deserialize an optional protobuf `int64` as LiveKit emits it.
///
/// LiveKit serializes webhook bodies with ProtoJSON, which encodes `int64`
/// as a decimal JSON string (`"createdAt": "1782907200"`). Plain JSON
/// numbers and `null` are accepted too; a malformed string or a value
/// outside the `i64` range is a decode error.
fn proto_int64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Int64Visitor;

    impl serde::de::Visitor<'_> for Int64Visitor {
        type Value = Option<i64>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an int64 as a JSON number, decimal string, or null")
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            i64::try_from(v)
                .map(Some)
                .map_err(|_| E::custom(format!("int64 out of range: {v}")))
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            v.parse::<i64>()
                .map(Some)
                .map_err(|_| E::invalid_value(serde::de::Unexpected::Str(v), &self))
        }
    }

    deserializer.deserialize_any(Int64Visitor)
}

/// Common shape for events that name a specific (room, participant).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParticipantEnvelope {
    /// Envelope-level event id per LK's documented webhook shape.
    /// Optional only because LK has shipped payloads without it
    /// historically; the dedupe path treats absence as "not
    /// deduplicable" rather than failing.
    pub id: Option<String>,
    /// LiveKit envelope `createdAt` (unix seconds). Optional for
    /// backward compatibility; when present it orders redelivered
    /// events so a stale re-executed join cannot roll a participant
    /// sid backward (#1612 review round 12).
    #[serde(default, rename = "createdAt", deserialize_with = "proto_int64")]
    pub created_at: Option<i64>,
    pub room: RoomInfo,
    pub participant: ParticipantInfo,
}

/// Common shape for events that name a room without a participant
/// (`room_started`, `room_finished`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomEnvelope {
    pub id: Option<String>,
    /// See [`ParticipantEnvelope::created_at`].
    #[serde(default, rename = "createdAt", deserialize_with = "proto_int64")]
    pub created_at: Option<i64>,
    pub room: RoomInfo,
}

/// LiveKit room name and incarnation evidence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomInfo {
    /// The classified address from the authenticated room payload.
    pub name: WebhookRoom,
    /// LiveKit-internal opaque room sid. Used to distinguish a stale
    /// webhook for an older room incarnation from a newer call reusing
    /// the same human room name.
    #[serde(default)]
    pub sid: Option<RoomSid>,
}

/// LiveKit `ParticipantInfo` projection. Identity round-trips the stringified
/// [`jid::FullJid`] in the JWT's `sub`; signed generation attributes distinguish
/// old media from a successor after delayed observation or process restart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParticipantInfo {
    pub identity: String,
    #[serde(default)]
    pub sid: Option<ParticipantSid>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub attributes: ParticipantAttributes,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ApiSecret;
    use jsonwebtoken::{encode, EncodingKey, Header};
    use serde_json::json;

    #[test]
    fn signed_issuer_names_the_only_candidate_key() {
        let secret = fixture_secret();
        for iss in [json!(null), json!(""), json!("   "), json!(1)] {
            let token = sign_claims(&secret, &json!({"iss":iss}));
            assert!(webhook_issuer(Some(&token)).is_err());
        }
        let token = sign_claims(&secret, &json!({"iss":"hook-test"}));
        assert_eq!(
            webhook_issuer(Some(&token)).expect("issuer").as_str(),
            "hook-test"
        );
    }

    #[test]
    fn recorder_and_ingress_take_their_room_from_verified_service_info() {
        let secret = fixture_secret();
        for (event, key, field) in [
            ("egress_ended", "egressInfo", "roomName"),
            ("ingress_started", "ingress_info", "room_name"),
        ] {
            let body = serde_json::to_vec(&json!({
                "event":event, "id":"EV_record", "room":{"name":"unrelated"},
                (key):{(field):"meeting@muc.owned.test"}
            }))
            .expect("body");
            let token = sign_for_body(&secret, &body);
            let event = verify_webhook_signature(&secret, Some(&token), &body).expect("verified");
            assert!(
                matches!(event.room(), Some(WebhookRoom::Call(id)) if id.as_str() == "meeting@muc.owned.test")
            );
            assert_eq!(event.event_id(), Some("EV_record"));
        }
    }

    #[test]
    fn verified_addresses_distinguish_probes_invalid_names_and_missing_rooms() {
        let secret = fixture_secret();
        let verify = |body: serde_json::Value| {
            let bytes = serde_json::to_vec(&body).expect("body");
            let jwt = sign_for_body(&secret, &bytes);
            verify_webhook_signature(&secret, Some(&jwt), &bytes).expect("verified")
        };
        let probe = "waddle-probe-~f3fd8debfe7d49c6ac0f8e633e0fc89a";
        for body in [
            json!({"event":"egress_started","egressInfo":{"roomName":probe}}),
            json!({"event":"room_finished","room":{"name":probe}}),
        ] {
            let event = verify(body);
            assert!(
                matches!(event.room(), Some(WebhookRoom::Probe(name)) if name.as_str() == probe)
            );
        }
        for name in ["waddle-probe-~invalid", "bad room", "a/b", &"a".repeat(257)] {
            let event = verify(json!({"event":"ingress_ended","ingressInfo":{"roomName":name}}));
            assert_eq!(event.room(), Some(&WebhookRoom::Invalid));
        }
        let missing = verify(json!({"event":"egress_ended","room":{"name":"do-not-use"}}));
        assert_eq!(missing.room(), None);
    }

    fn fixture_secret() -> ApiSecret {
        ApiSecret::from_text("test-secret-with-at-least-32-bytes-of-entropy")
            .expect("fixture secret meets length minimum")
    }

    fn body_sha256_claim(body: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(body);
        let digest = hasher.finalize();
        Base64Standard.encode(digest)
    }

    fn sign_claims(secret: &ApiSecret, claims: &serde_json::Value) -> String {
        encode(
            &Header::default(),
            claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .expect("encode test JWT")
    }

    fn sign_for_body(secret: &ApiSecret, body: &[u8]) -> String {
        let claims = json!({
            "sha256": body_sha256_claim(body),
            "exp": (chrono::Utc::now() + chrono::Duration::seconds(60)).timestamp(),
            "iat": chrono::Utc::now().timestamp(),
        });
        sign_claims(secret, &claims)
    }

    #[test]
    fn verifies_a_well_formed_participant_left_payload() {
        let secret = fixture_secret();
        let body = serde_json::to_vec(&json!({
            "event": "participant_left",
            "id": "EV_test_1",
            "room": { "name": "general@muc.test", "sid": "RM_xxx" },
            "participant": {
                "identity": "alice@waddle.test/desktop",
                "sid": "PA_xxx",
                "state": "DISCONNECTED",
            },
        }))
        .unwrap();
        let auth = format!("Bearer {}", sign_for_body(&secret, &body));

        let event = verify_webhook_signature(&secret, Some(&auth), &body).expect("verify");
        match event {
            LiveKitWebhookEvent::ParticipantLeft(env) => {
                assert_eq!(env.id.as_deref(), Some("EV_test_1"));
                assert_eq!(
                    env.room.name,
                    WebhookRoom::from("general@muc.test".to_owned())
                );
                assert_eq!(
                    env.room.sid,
                    Some(RoomSid::try_new("RM_xxx").expect("valid typed room sid"))
                );
                assert_eq!(env.participant.identity, "alice@waddle.test/desktop");
                assert_eq!(
                    env.participant.sid,
                    Some(ParticipantSid::try_new("PA_xxx").expect("valid typed participant sid"))
                );
            }
            other => panic!("expected ParticipantLeft, got {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_sid_shapes_during_payload_parse() {
        let secret = fixture_secret();
        let body = serde_json::to_vec(&json!({
            "event": "participant_left",
            "room": { "name": "general@muc.test", "sid": "" },
            "participant": { "identity": "alice@waddle.test/desktop", "sid": "PA_xxx" },
        }))
        .unwrap();
        let auth = format!("Bearer {}", sign_for_body(&secret, &body));

        let err = verify_webhook_signature(&secret, Some(&auth), &body).unwrap_err();
        assert!(matches!(err, WebhookVerifyError::BodyJson(_)));
    }

    #[test]
    fn accepts_bare_jwt_without_bearer_prefix() {
        let secret = fixture_secret();
        let body =
            serde_json::to_vec(&json!({ "event": "room_finished", "room": { "name": "x" } }))
                .unwrap();
        let token = sign_for_body(&secret, &body);
        verify_webhook_signature(&secret, Some(&token), &body).expect("bare JWT also accepted");
    }

    #[test]
    fn rejects_missing_authorization() {
        let secret = fixture_secret();
        let body = b"{}";
        let err = verify_webhook_signature(&secret, None, body).unwrap_err();
        assert!(matches!(err, WebhookVerifyError::MissingAuthorization));
    }

    #[test]
    fn authorization_shape_requires_signed_compact_jwt_before_key_selection() {
        assert!(matches!(
            validate_webhook_authorization_header(None),
            Err(WebhookVerifyError::MissingAuthorization)
        ));
        for malformed in ["", "Bearer", "Bearer ", "Bearer not-a-jwt", "Bearer a.b."] {
            assert!(matches!(
                validate_webhook_authorization_header(Some(malformed)),
                Err(WebhookVerifyError::MalformedAuthorization)
            ));
        }
        let token = sign_for_body(&fixture_secret(), b"{}");
        assert!(validate_webhook_authorization_header(Some(&token)).is_ok());
        assert!(validate_webhook_authorization_header(Some(&format!("Bearer {token}"))).is_ok());
    }

    #[test]
    fn rejects_a_payload_that_does_not_match_the_signed_hash() {
        let secret = fixture_secret();
        let signed_for = serde_json::to_vec(&json!({"event": "participant_left", "room": {"name": "a"}, "participant": {"identity": "x"}})).unwrap();
        let auth = format!("Bearer {}", sign_for_body(&secret, &signed_for));
        // Send a different body than the one whose hash is in the JWT.
        let tampered =
            serde_json::to_vec(&json!({"event": "room_finished", "room": {"name": "b"}})).unwrap();
        let err = verify_webhook_signature(&secret, Some(&auth), &tampered).unwrap_err();
        assert!(matches!(err, WebhookVerifyError::BodyHashMismatch));
    }

    #[test]
    fn rejects_a_jwt_without_an_exp_claim() {
        let secret = fixture_secret();
        let body =
            serde_json::to_vec(&json!({"event": "room_finished", "room": {"name": "x"}})).unwrap();
        let claims = json!({
            "sha256": body_sha256_claim(&body),
            "iat": chrono::Utc::now().timestamp(),
        });
        let auth = format!("Bearer {}", sign_claims(&secret, &claims));
        let err = verify_webhook_signature(&secret, Some(&auth), &body).unwrap_err();
        assert!(
            matches!(
                &err,
                WebhookVerifyError::Jwt(jwt)
                    if matches!(
                        jwt.kind(),
                        jsonwebtoken::errors::ErrorKind::MissingRequiredClaim(claim)
                            if claim == "exp"
                    )
            ),
            "expected missing-exp rejection, got {err:?}"
        );
    }

    #[test]
    fn rejects_an_expired_jwt() {
        let secret = fixture_secret();
        let body =
            serde_json::to_vec(&json!({"event": "room_finished", "room": {"name": "x"}})).unwrap();
        let claims = json!({
            "sha256": body_sha256_claim(&body),
            // Older than the 30s clock-skew leeway, so it must bounce.
            "exp": (chrono::Utc::now() - chrono::Duration::seconds(120)).timestamp(),
            "iat": (chrono::Utc::now() - chrono::Duration::seconds(180)).timestamp(),
        });
        let auth = format!("Bearer {}", sign_claims(&secret, &claims));
        let err = verify_webhook_signature(&secret, Some(&auth), &body).unwrap_err();
        assert!(matches!(err, WebhookVerifyError::Jwt(_)));
    }

    #[test]
    fn rejects_a_jwt_signed_with_a_different_secret() {
        let secret = fixture_secret();
        let other = ApiSecret::from_text("different-test-secret-that-is-also-long-enough").unwrap();
        let body =
            serde_json::to_vec(&json!({"event": "room_finished", "room": {"name": "x"}})).unwrap();
        let auth = format!("Bearer {}", sign_for_body(&other, &body));
        let err = verify_webhook_signature(&secret, Some(&auth), &body).unwrap_err();
        assert!(matches!(err, WebhookVerifyError::Jwt(_)));
    }

    #[test]
    fn unknown_event_kinds_parse_to_other_variant() {
        let secret = fixture_secret();
        let body = serde_json::to_vec(&json!({ "event": "egress_started" })).unwrap();
        let auth = format!("Bearer {}", sign_for_body(&secret, &body));
        let event = verify_webhook_signature(&secret, Some(&auth), &body).expect("verify");
        assert_eq!(event, LiveKitWebhookEvent::Other);
        assert_eq!(event.event_id(), None);
    }

    #[test]
    fn verified_participant_webhook_preserves_typed_generation_attributes() {
        let secret = fixture_secret();
        let generation: waddle_xmpp_core::OccupancySessionGeneration =
            "2ad5f39a-638e-4ba3-87ab-d0a9be491f5b"
                .parse()
                .expect("generation");
        let body = serde_json::to_vec(&json!({
            "event": "participant_joined", "room": { "name": "general@muc.test" },
            "participant": { "identity": "alice@waddle.test/desktop", "sid": "PA_joined",
                "attributes": { "waddle.occupancy_generation": generation.to_string() } }
        }))
        .expect("body");
        let auth = format!("Bearer {}", sign_for_body(&secret, &body));
        let event = verify_webhook_signature(&secret, Some(&auth), &body).expect("verify");
        let LiveKitWebhookEvent::ParticipantJoined(envelope) = event else {
            panic!("expected participant joined");
        };
        assert_eq!(
            envelope.participant.attributes.media_generation,
            Some(generation)
        );
    }

    #[test]
    fn verified_leave_preserves_departure_when_generation_attribute_is_unrecognized() {
        let secret = fixture_secret();
        for generation in [
            json!("not-a-generation"),
            json!("v2:unknown-generation"),
            json!(""),
            json!(42),
            json!({ "version": 2 }),
            json!(["unexpected"]),
            json!(null),
        ] {
            let body = serde_json::to_vec(&json!({
                "event": "participant_left",
                "id": "EV_leave",
                "createdAt": 123,
                "room": { "name": "general@muc.test", "sid": "RM_live" },
                "participant": {
                    "identity": "alice@waddle.test/desktop",
                    "sid": "PA_left",
                    "state": "DISCONNECTED",
                    "attributes": { "waddle.occupancy_generation": generation }
                }
            }))
            .expect("body");
            let auth = format!("Bearer {}", sign_for_body(&secret, &body));
            let event = verify_webhook_signature(&secret, Some(&auth), &body)
                .expect("invalid optional evidence must not lose a verified departure");
            assert_eq!(event.event_id(), Some("EV_leave"));
            let LiveKitWebhookEvent::ParticipantLeft(envelope) = event else {
                panic!("expected participant left");
            };
            assert_eq!(envelope.created_at, Some(123));
            assert_eq!(
                envelope.room.name,
                WebhookRoom::from("general@muc.test".to_owned())
            );
            assert_eq!(
                envelope.room.sid,
                Some(RoomSid::try_new("RM_live").expect("room SID"))
            );
            assert_eq!(envelope.participant.identity, "alice@waddle.test/desktop");
            assert_eq!(
                envelope.participant.sid,
                Some(ParticipantSid::try_new("PA_left").expect("participant SID"))
            );
            assert_eq!(envelope.participant.state.as_deref(), Some("DISCONNECTED"));
            assert_eq!(
                envelope.participant.attributes.media_generation, None,
                "unrecognized attributes provide no generation evidence"
            );
        }
    }

    #[test]
    fn event_id_round_trips_through_typed_variants() {
        let env = ParticipantEnvelope {
            id: Some("EV_42".into()),
            created_at: None,
            room: RoomInfo {
                name: WebhookRoom::Call(CallId::try_new("r").expect("call ID")),
                sid: None,
            },
            participant: ParticipantInfo {
                identity: "alice@waddle.test/desktop".into(),
                sid: None,
                state: None,
                attributes: ParticipantAttributes::default(),
            },
        };
        let event = LiveKitWebhookEvent::ParticipantLeft(env);
        assert_eq!(event.event_id(), Some("EV_42"));
    }

    fn created_at_of(value: serde_json::Value) -> Result<Option<i64>, serde_json::Error> {
        let mut body = json!({ "event": "room_finished", "room": { "name": "r" } });
        if let Some(v) = value_or_missing(value) {
            body["createdAt"] = v;
        }
        match serde_json::from_value(body)? {
            LiveKitWebhookEvent::RoomFinished(env) => Ok(env.created_at),
            other => panic!("expected RoomFinished, got {other:?}"),
        }
    }

    /// `Value::Bool(false)` is never a valid field value here, so the tests
    /// use a unit marker for "omit the field".
    fn value_or_missing(value: serde_json::Value) -> Option<serde_json::Value> {
        (value != json!("<missing>")).then_some(value)
    }

    #[test]
    fn created_at_accepts_protojson_string_number_null_and_missing() {
        assert_eq!(
            created_at_of(json!("1782907200")).unwrap(),
            Some(1782907200)
        );
        assert_eq!(created_at_of(json!(1782907200)).unwrap(), Some(1782907200));
        assert_eq!(created_at_of(json!("-5")).unwrap(), Some(-5));
        assert_eq!(created_at_of(json!(i64::MAX)).unwrap(), Some(i64::MAX));
        assert_eq!(created_at_of(json!(null)).unwrap(), None);
        assert_eq!(created_at_of(json!("<missing>")).unwrap(), None);
    }

    #[test]
    fn created_at_rejects_malformed_and_overflowing_values() {
        for bad in [
            json!(""),
            json!("abc"),
            json!("12.5"),
            json!(" 1"),
            json!("9223372036854775808"),
            json!(9223372036854775808u64),
            json!(1.5),
            json!(true),
            json!({}),
        ] {
            assert!(created_at_of(bad.clone()).is_err(), "should reject {bad}");
        }
    }
}
