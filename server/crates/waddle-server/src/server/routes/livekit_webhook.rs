//! `/api/v1/livekit/webhook` ingestion: LiveKit → MUC Muji-presence bridge.
//!
//! LiveKit posts signed webhook deliveries when participant /
//! room lifecycle events fire (see <https://docs.livekit.io/home/server/webhooks/>).
//! This handler is the **server-side authority** that makes the chat
//! UI's XEP-0272 Muji presence state reflect the SFU's truth without
//! waiting for XMPP-level XEP-0198 SM timeouts (~minutes) to clean
//! up dead resources.
//!
//! Wire shape stays XEP-0272 conformant: the handler dispatches the
//! same `ClearMujiPresence` room-actor message the existing
//! client-driven path uses, then broadcasts the resulting per-session
//! Muji state via `<presence/>` to remaining occupants. Server-
//! originated MUC presence is XEP-0045 §7.7-permitted when the server
//! is the MUC service, and is already precedented in the
//! XMPP-disconnect cleanup path (`cleanup.rs`).
//!
//! Signature verification + replay protection live in
//! [`waddle_sfu::verify_webhook_signature`]; this module composes
//! that with the MUC dispatch + SFU registry teardown.

use crate::audit_trail::{ParticipantLeaveReason, ParticipantObservation};
use crate::call_binding::CallBinding;
use crate::call_binding_runtime::CallBindingManagerError;
use crate::call_teardown_outbox::CallTeardownIntent;
use crate::call_teardown_outbox::CallTeardownOutboxError;
use crate::call_teardown_outbox::TeardownTarget;
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};

use axum::body::Bytes;
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use chrono::{DateTime, Utc};
use jid::{BareJid, FullJid};
use tracing::{debug, info, warn};
use waddle_broker_core::identity::TenantId;
use waddle_sfu::{
    peek_unverified_room_name, validate_webhook_authorization_header, verify_webhook_signature,
    AdminCallSite, CallBindingId, CallCorrelationId, CallId, CallRoomOwner, LiveKitWebhookEvent,
    ObservedCallSids, ParticipantEnvelope, ProbeRoomName, RoomEnvelope, RoomSid, SfuReconciler,
    SidObservationDisposition, TeardownDisposition, WebhookVerifyError, RECONCILE_GRACE_SECONDS,
};
use waddle_xmpp::telemetry::attributes::{
    MetricAttribute, TenantLabel, WebhookEventType, WebhookOutcome,
};
use waddle_xmpp::telemetry::call::increment_call_teardown_stale_dropped;

use super::muc_muji_clear::{
    clear_muji_presence_for_departure_bound, clear_muji_presence_only_bound,
    enqueue_muji_presence_clear_only, DepartureEvidence, WebhookEffectOutcome,
};
use super::webhook_delivery::{WebhookDeliveryObservation, WebhookDeliveryStore, WebhookEventId};
use super::websocket::{note_participant_left_by_call_id, WebSocketState};
use crate::server::tenant_runtime::TenantRuntime;

/// The LiveKit webhook router. LiveKit is one shared SFU, so one endpoint
/// serves every tenant; each delivery is routed to its tenant by room name
/// and deduplicated in that tenant's own ledger.
pub fn router(websocket_state: Arc<WebSocketState>) -> Router {
    Router::new()
        .route("/api/v1/livekit/webhook", post(livekit_webhook_handler))
        .layer(Extension(websocket_state))
        .layer(middleware::from_fn_with_state(
            Arc::new(WebhookIngressBudget::new(512, 32)),
            admit_webhook_ingress,
        ))
}

/// A bounded per-router ingress budget, independent of the untrusted room
/// name or remote identity. Key selection needs a durable binding read before
/// signature verification, so do not let arbitrary JWT-shaped requests queue
/// unbounded lookup work or allocate per-caller rate-limit entries.
struct WebhookIngressBudget {
    per_second: usize,
    window: Mutex<(Instant, usize)>,
    concurrent: tokio::sync::Semaphore,
}

impl WebhookIngressBudget {
    fn new(per_second: usize, concurrent: usize) -> Self {
        Self {
            per_second,
            window: Mutex::new((Instant::now(), 0)),
            concurrent: tokio::sync::Semaphore::new(concurrent),
        }
    }

    fn try_enter_at(&self, now: Instant) -> Option<tokio::sync::SemaphorePermit<'_>> {
        let permit = self.concurrent.try_acquire().ok()?;
        let mut window = self
            .window
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if now.saturating_duration_since(window.0) >= StdDuration::from_secs(1) {
            *window = (now, 0);
        }
        if window.1 >= self.per_second {
            return None;
        }
        window.1 += 1;
        Some(permit)
    }
}

async fn admit_webhook_ingress(
    State(budget): State<Arc<WebhookIngressBudget>>,
    request: Request,
    next: Next,
) -> Response {
    let auth = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if validate_webhook_authorization_header(auth).is_err() {
        return reject_unverified_webhook(WebhookOutcome::SignatureFailed).into_response();
    }
    let Some(_permit) = budget.try_enter_at(Instant::now()) else {
        record_webhook_outcome(
            TenantLabel::UNKNOWN,
            WebhookEventType::Unknown,
            WebhookOutcome::RetryableFailure,
        );
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    next.run(request).await
}

/// Why a delivery has no tenant ledger to run against.
enum WebhookTenantError {
    /// The room names a service no served tenant runs. Permanent: LiveKit
    /// retrying the same delivery cannot make a tenant appear.
    Unknown,
    /// The tenant is routable but its runtime is not built yet (a routing
    /// reload in flight). Transient: the retry finds it.
    NotReady(TenantId),
}

/// The tenant a delivery belongs to, from the room name LiveKit reports: a
/// MUC room's tenant is the one running its MUC service, a 1:1 call's the
/// one whose accounts include the initiator. A delivery with no room name,
/// or one that is neither shape, has no tenant of its own and runs against
/// the default tenant.
fn webhook_tenant(
    state: &WebSocketState,
    room_name: Option<&str>,
) -> Result<Arc<TenantRuntime>, WebhookTenantError> {
    let app_state = &state.deps.app_state;
    let resolver = &app_state.tenant_resolver;
    let tenant_id = match room_name.and_then(CallRoomOwner::parse) {
        Some(CallRoomOwner::MucRoom(room)) => resolver
            .tenant_for_muc_domain(room.domain().as_str())
            .map(|tenant| tenant.tenant_id),
        Some(CallRoomOwner::Initiator(initiator)) => resolver
            .tenant_for_account_domain(initiator.domain().as_str())
            .map(|tenant| tenant.tenant_id),
        None => Some(state.default_tenant().tenant_id().clone()),
    }
    .ok_or(WebhookTenantError::Unknown)?;
    app_state
        .tenant_runtime(&tenant_id)
        .ok_or(WebhookTenantError::NotReady(tenant_id))
}

/// Which LiveKit payload kind a delivery carried, as the closed
/// metric attribute (#1452).
fn webhook_event_type(event: &LiveKitWebhookEvent) -> WebhookEventType {
    match event {
        LiveKitWebhookEvent::ParticipantJoined(_) => WebhookEventType::ParticipantJoined,
        LiveKitWebhookEvent::ParticipantLeft(_) => WebhookEventType::ParticipantLeft,
        LiveKitWebhookEvent::ParticipantConnectionAborted(_) => {
            WebhookEventType::ParticipantConnectionAborted
        }
        LiveKitWebhookEvent::RoomFinished(_) => WebhookEventType::RoomFinished,
        LiveKitWebhookEvent::Other => WebhookEventType::Other,
    }
}

/// The LiveKit room name a typed delivery names, or `None` for a
/// payload kind Waddle does not model. This is the join key for
/// [`CallCorrelationId`] — the client and the server call-setup path
/// derive the same value from the same room name (#1452).
fn webhook_room_name(event: &LiveKitWebhookEvent) -> Option<&str> {
    match event {
        LiveKitWebhookEvent::ParticipantJoined(env)
        | LiveKitWebhookEvent::ParticipantLeft(env)
        | LiveKitWebhookEvent::ParticipantConnectionAborted(env) => Some(env.room.name.as_str()),
        LiveKitWebhookEvent::RoomFinished(env) => Some(env.room.name.as_str()),
        LiveKitWebhookEvent::Other => None,
    }
}

async fn livekit_webhook_handler(
    Extension(state): Extension<Arc<WebSocketState>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if validate_webhook_authorization_header(auth).is_err() {
        return reject_unverified_webhook(WebhookOutcome::SignatureFailed);
    }
    let peeked_room = peek_unverified_room_name(&body);
    // Probe names cannot be CallIds. Acknowledge without authenticating a
    // call delivery or touching tenant state, even for a probe on a retired SFU.
    if peeked_room.as_deref().is_some_and(ProbeRoomName::matches) {
        record_webhook_outcome(
            TenantLabel::UNKNOWN,
            WebhookEventType::Unknown,
            WebhookOutcome::ProbeRoom,
        );
        return StatusCode::OK;
    }
    let Some(sfu) = state.deps.protocol.sfu.as_ref() else {
        warn!("LiveKit webhook received but no SFU is configured; dropping");
        return StatusCode::SERVICE_UNAVAILABLE;
    };

    // Which secret signed this delivery depends on which SFU sent it, and a
    // tenant with a dedicated SFU has its own key. The room name in the body
    // says whose SFU that is, but it is read BEFORE the signature is
    // verified, so it is only a hint for choosing the secret:
    //
    // * Only `room.name` is read ([`peek_unverified_room_name`]); nothing else
    //   of the unverified body is used.
    // * In durable mode, choose only the SFU of the room's existing binding,
    //   even if its tenant now uses another provider. Do not fall back to the
    //   current manifest if there is no binding. In legacy mode, the tenant's
    //   configured SFU provides the secret.
    // * The signed body hash binds the verified body to the bytes peeked here,
    //   and after verification the typed event's room must equal the peeked
    //   one, so a body that parses differently here and there is rejected
    //   instead of being routed on one tenant's secret and applied to
    //   another's room.
    let manager = state.deps.app_state.call_binding_manager();
    let mut bound = None;
    let secret = if let Some(manager) = manager {
        let Some(call_id) = peeked_room
            .as_deref()
            .and_then(|room| CallId::try_new(room).ok())
        else {
            return reject_unverified_webhook(WebhookOutcome::SignatureFailed);
        };
        // The unverified room is only a lookup hint, never an admission or
        // provider-selection instruction. Without an active binding the
        // sender cannot be authenticated against its exact provider. Reject
        // just as we would reject an invalid signature for a bound room.
        let binding = match manager.resolve_existing(&call_id).await {
            Ok(Some(binding)) => binding,
            Ok(None)
            | Err(CallBindingManagerError::UnknownOwner | CallBindingManagerError::NoBinding) => {
                return reject_unverified_webhook(WebhookOutcome::SignatureFailed);
            }
            Err(error) => {
                warn!(%call_id, %error, "durable webhook binding unavailable");
                return reject_unverified_webhook(WebhookOutcome::RetryableFailure);
            }
        };
        let Some(secret) = manager
            .router()
            .webhook_secret_for_binding(&call_id, binding.id)
        else {
            warn!(%call_id, "bound LiveKit webhook secret unavailable");
            return reject_unverified_webhook(WebhookOutcome::RetryableFailure);
        };
        bound = Some(binding);
        secret
    } else {
        match peeked_room
            .as_deref()
            .and_then(|room| CallId::try_new(room).ok())
        {
            Some(call_id) => match sfu.webhook_secret_for_call(&call_id) {
                Some(secret) => secret,
                None => {
                    warn!(%call_id, "LiveKit webhook secret unavailable");
                    return reject_unverified_webhook(WebhookOutcome::RetryableFailure);
                }
            },
            None => match sfu.webhook_secret_for_room(
                peeked_room
                    .as_deref()
                    .and_then(CallRoomOwner::parse)
                    .as_ref(),
            ) {
                Some(secret) => secret,
                None => {
                    warn!("LiveKit webhook secret unavailable for the delivery's tenant");
                    return reject_unverified_webhook(WebhookOutcome::RetryableFailure);
                }
            },
        }
    };

    let event = match verify_webhook_signature(&secret, auth, &body) {
        Ok(event) => event,
        Err(WebhookVerifyError::MissingAuthorization)
        | Err(WebhookVerifyError::MalformedAuthorization) => {
            record_webhook_outcome(
                TenantLabel::UNKNOWN,
                WebhookEventType::Unknown,
                WebhookOutcome::SignatureFailed,
            );
            return StatusCode::UNAUTHORIZED;
        }
        Err(WebhookVerifyError::Jwt(error)) => {
            record_webhook_outcome(
                TenantLabel::UNKNOWN,
                WebhookEventType::Unknown,
                WebhookOutcome::SignatureFailed,
            );
            warn!(error = ?error, "LiveKit webhook JWT validation failed");
            return StatusCode::UNAUTHORIZED;
        }
        Err(WebhookVerifyError::MissingBodyHash) | Err(WebhookVerifyError::BodyHashMismatch) => {
            record_webhook_outcome(
                TenantLabel::UNKNOWN,
                WebhookEventType::Unknown,
                WebhookOutcome::SignatureFailed,
            );
            return StatusCode::UNAUTHORIZED;
        }
        Err(WebhookVerifyError::BodyJson(error)) => {
            record_webhook_outcome(
                TenantLabel::UNKNOWN,
                WebhookEventType::Unknown,
                WebhookOutcome::DecodeFailed,
            );
            warn!(error = ?error, "LiveKit webhook body JSON parse failed");
            return StatusCode::BAD_REQUEST;
        }
    };

    if webhook_room_name(&event).is_some_and(|room| Some(room) != peeked_room.as_deref()) {
        record_webhook_outcome(
            TenantLabel::UNKNOWN,
            WebhookEventType::Unknown,
            WebhookOutcome::SignatureFailed,
        );
        warn!("LiveKit webhook room differs from the room its secret was chosen for; rejecting");
        return StatusCode::UNAUTHORIZED;
    }

    if let Some(binding) = &bound {
        let participant = match &event {
            LiveKitWebhookEvent::ParticipantJoined(env)
            | LiveKitWebhookEvent::ParticipantLeft(env)
            | LiveKitWebhookEvent::ParticipantConnectionAborted(env) => Some(env),
            _ => None,
        };
        if let Some(env) = participant {
            if env.participant.attributes.binding_id != Some(binding.id) {
                record_webhook_outcome(
                    TenantLabel::UNKNOWN,
                    webhook_event_type(&event),
                    WebhookOutcome::PermanentFailure,
                );
                warn!(call_id = %binding.call_id, "webhook participant belongs to a different or unknown durable incarnation");
                return StatusCode::OK;
            }
        }
    }
    let event_type = webhook_event_type(&event);
    let correlation = webhook_room_name(&event).map(CallCorrelationId::for_room_name);
    let call_id_field = correlation
        .as_ref()
        .map(CallCorrelationId::as_str)
        .unwrap_or("unknown");

    // The tenant is the one whose secret verified: the peeked room, which an
    // event that names a room equals (checked above).
    let (tenant_id, deliveries) = if let (Some(manager), Some(binding)) = (manager, &bound) {
        let Some(ledger) = manager.binding_webhook_deliveries(&binding.call_id) else {
            return StatusCode::SERVICE_UNAVAILABLE;
        };
        ledger
    } else {
        match webhook_tenant(&state, peeked_room.as_deref()) {
            Ok(tenant) => (
                tenant.tenant_id().clone(),
                tenant.webhook_deliveries().clone(),
            ),
            Err(WebhookTenantError::Unknown) => {
                // Permanent: no retry can make an unserved tenant appear, and a
                // non-2xx would have LiveKit redeliver it for nothing. Ack it
                // and count it, so a misrouted or removed tenant is visible.
                record_webhook_outcome(
                    TenantLabel::UNKNOWN,
                    event_type,
                    WebhookOutcome::UnknownTenant,
                );
                warn!(
                    event_id = ?event.event_id(),
                    event = %event_type.value(),
                    room = ?webhook_room_name(&event),
                    call.id = %call_id_field,
                    "LiveKit webhook names a room of no served tenant; acknowledging without effects",
                );
                return StatusCode::OK;
            }
            Err(WebhookTenantError::NotReady(tenant_id)) => {
                warn!(
                    event = %event_type.value(),
                    call.id = %call_id_field,
                    "LiveKit webhook tenant has no runtime yet; asking LiveKit to retry",
                );
                record_webhook_outcome(
                    TenantLabel::of(&tenant_id),
                    event_type,
                    WebhookOutcome::RetryableFailure,
                );
                return StatusCode::SERVICE_UNAVAILABLE;
            }
        }
    };
    // Bounded: a served tenant's id or `unknown`, never the room name.
    let tenant_label = TenantLabel::of(&tenant_id);
    let first_seen = if let Some(event_id) = event.event_id().and_then(WebhookEventId::try_new) {
        match deliveries.observe(&event_id).await {
            Ok(WebhookDeliveryObservation::Done) => {
                record_webhook_outcome(tenant_label, event_type, WebhookOutcome::Duplicate);
                debug!(
                    event_id = %event_id,
                    event = %event_type.value(),
                    call.id = %call_id_field,
                    "LiveKit webhook duplicate; dropping",
                );
                return StatusCode::OK;
            }
            Ok(WebhookDeliveryObservation::Processing { first_seen_ms }) => {
                DateTime::from_timestamp_millis(first_seen_ms)
            }
            Err(error) => {
                warn!(
                    event_id = %event_id,
                    event = %event_type.value(),
                    error = %error,
                    "failed to record LiveKit webhook delivery; asking LiveKit to retry"
                );
                record_webhook_outcome(tenant_label, event_type, WebhookOutcome::RetryableFailure);
                return StatusCode::SERVICE_UNAVAILABLE;
            }
        }
    } else {
        None
    };
    record_webhook_outcome(tenant_label, event_type, WebhookOutcome::Received);
    // One disposition line per accepted delivery (#1452): what LiveKit
    // sent, which call it belongs to, and that we took it. Paired with
    // the `waddle.call.webhook.events` counter so a silent ingestion
    // stall is visible in both logs and metrics.
    info!(
        event = %event_type.value(),
        event_id = ?event.event_id(),
        call.id = %call_id_field,
        outcome = %WebhookOutcome::Received.value(),
        "LiveKit webhook accepted",
    );

    // A delivery may spend time in the durable replay ledger. Revalidate
    // the selected incarnation before applying the now-verified effects.
    let still_bound = match (bound.as_mut(), manager) {
        (Some(binding), Some(manager)) => match manager.resolve_existing(&binding.call_id).await {
            Ok(Some(current)) if current.id == binding.id => {
                *binding = current;
                true
            }
            Ok(Some(_)) => false,
            Ok(None) => false,
            Err(error) => {
                warn!(call_id = %binding.call_id, %error, "webhook binding refresh failed");
                return StatusCode::SERVICE_UNAVAILABLE;
            }
        },
        _ => true,
    };
    let effect_outcome = if !still_bound {
        WebhookEffectOutcome::Stale
    } else {
        match &event {
            LiveKitWebhookEvent::ParticipantLeft(env) => {
                process_participant_left(&state, env, bound.as_ref(), true, first_seen).await
            }
            LiveKitWebhookEvent::ParticipantConnectionAborted(env) => {
                process_participant_left(&state, env, bound.as_ref(), false, first_seen).await
            }
            LiveKitWebhookEvent::RoomFinished(env) if bound.is_some() => match bound.as_ref() {
                Some(binding) => process_bound_room_finished(&state, env, binding).await,
                None => WebhookEffectOutcome::Stale,
            },
            LiveKitWebhookEvent::RoomFinished(env) => {
                // LiveKit typically emits `participant_left` for every
                // still-connected participant before `room_finished`, but
                // each event is retried independently — a brief outage on
                // our endpoint can exhaust the 5-retry budget for some
                // participants while later events deliver successfully.
                // Iterate the SFU registry's surviving identities and
                // clear each one's MUC state as a safety net so a
                // straggling participant_left loss can't leave permanent
                // ghost Muji presence in the room.
                info!(room = %env.room.name, "LiveKit reported room finished; sweeping surviving participants");
                match CallId::try_new(env.room.name.clone()) {
                    Ok(call_id) => {
                        let survivors = sfu.participants_for_call(&call_id);
                        if survivors.is_empty() {
                            if let Ok(room_jid) = env.room.name.parse::<BareJid>() {
                                match env.room.sid.as_ref() {
                                    Some(room_sid) => {
                                        let enqueue_outcome =
                                            enqueue_muji_room_sweep(&state, &room_jid, room_sid)
                                                .await;
                                        match enqueue_outcome {
                                            Ok(()) => WebhookEffectOutcome::Completed,
                                            Err(_) => WebhookEffectOutcome::Retryable(
                                                "teardown_outbox_enqueue_failed",
                                            ),
                                        }
                                    }
                                    None => {
                                        warn!(
                                            room = %env.room.name,
                                            "LiveKit room_finished webhook omitted the room SID; cannot enqueue owner-gated survivor sweep",
                                        );
                                        WebhookEffectOutcome::Permanent("missing_room_sid")
                                    }
                                }
                            } else {
                                WebhookEffectOutcome::Completed
                            }
                        } else {
                            let mut outcome = WebhookEffectOutcome::Completed;
                            for identity in survivors {
                                let survivor_outcome = process_participant_left_for_identity_bound(
                                    &state,
                                    &env.room.name,
                                    identity.as_jid().to_string().as_str(),
                                    Some(&observed_sids_for_room(env)),
                                    None,
                                )
                                .await;
                                if matches!(survivor_outcome, WebhookEffectOutcome::Retryable(_)) {
                                    outcome = survivor_outcome;
                                    break;
                                }
                                if matches!(survivor_outcome, WebhookEffectOutcome::Permanent(_)) {
                                    outcome = survivor_outcome;
                                }
                            }
                            outcome
                        }
                    }
                    Err(error) => {
                        warn!(
                            room = %env.room.name,
                            %error,
                            "LiveKit room_finished room name is not a valid call id; cannot sweep survivors",
                        );
                        WebhookEffectOutcome::Permanent("invalid_call_id")
                    }
                }
            }
            LiveKitWebhookEvent::ParticipantJoined(env) => {
                // Normally the join already flowed through Jingle
                // session-initiate → `register_call_participant`, but after
                // a process restart this webhook is also the authoritative
                // recovery signal that restores local registry membership.
                // The verified participant attributes identify the
                // credential that was redeemed.
                //
                // Self-hosted LiveKit derives permissions from the JWT at
                // join and does not invalidate previously-minted tokens
                // when permissions change (that is a LiveKit Cloud
                // feature), and our own JTI revocation is local
                // bookkeeping LiveKit never consults. So an occupant who
                // was de-voiced between mint and connect — or who
                // reconnects with a cached pre-demotion token — would
                // otherwise publish for the remainder of the token's TTL.
                // Re-deriving their current voice here and pushing it
                // converges them within one webhook round-trip.
                process_participant_joined(&state, env, bound.as_ref(), call_id_field).await
            }
            LiveKitWebhookEvent::Other => WebhookEffectOutcome::Completed,
        }
    };

    match effect_outcome {
        WebhookEffectOutcome::Retryable(reason) => {
            warn!(
                event_id = ?event.event_id(),
                event = %event_type.value(),
                call.id = %call_id_field,
                reason,
                "LiveKit webhook effects were not completed; asking LiveKit to retry"
            );
            record_webhook_outcome(tenant_label, event_type, WebhookOutcome::RetryableFailure);
            StatusCode::SERVICE_UNAVAILABLE
        }
        WebhookEffectOutcome::Completed
        | WebhookEffectOutcome::Stale
        | WebhookEffectOutcome::Permanent(_) => {
            if let WebhookEffectOutcome::Permanent(reason) = effect_outcome {
                warn!(
                    event_id = ?event.event_id(),
                    event = %event_type.value(),
                    call.id = %call_id_field,
                    reason,
                    "LiveKit webhook had a permanent effect failure; acknowledging delivery"
                );
                record_webhook_outcome(tenant_label, event_type, WebhookOutcome::PermanentFailure);
            }
            if let Some(event_id) = event.event_id().and_then(WebhookEventId::try_new) {
                if let Err(error) = deliveries.complete(&event_id).await {
                    warn!(
                        event_id = %event_id,
                        event = %event_type.value(),
                        error = %error,
                        "failed to complete LiveKit webhook delivery; asking LiveKit to retry"
                    );
                    record_webhook_outcome(
                        tenant_label,
                        event_type,
                        WebhookOutcome::RetryableFailure,
                    );
                    return StatusCode::SERVICE_UNAVAILABLE;
                }
            }
            StatusCode::OK
        }
    }
}

async fn process_participant_joined(
    state: &WebSocketState,
    env: &ParticipantEnvelope,
    binding: Option<&CallBinding>,
    call_id_field: &str,
) -> WebhookEffectOutcome {
    let observed_sids = observed_sids_for_participant(env);
    let mut reassert_only = false;
    if let (Some(binding), Some(manager)) = (binding, state.deps.app_state.call_binding_manager()) {
        if env.room.sid.is_none() {
            return WebhookEffectOutcome::Retryable("missing_room_sid");
        }
        let Ok(full_jid) = env.participant.identity.parse::<FullJid>() else {
            return WebhookEffectOutcome::Permanent("invalid_participant_jid");
        };
        let identity = waddle_sfu::Identity::from_jid(full_jid);
        // The exact provider observation is accepted by the owning tenant's
        // writer before any in-memory projection or acknowledged delivery.
        // An audit write failure leaves the durable observation unapplied.
        match manager
            .observe_participant_joined(
                binding,
                &identity,
                &observed_sids,
                env.participant.attributes.jti_hash.as_ref(),
            )
            .await
        {
            Ok(ParticipantObservation::Applied | ParticipantObservation::Duplicate) => {}
            Ok(ParticipantObservation::Ambiguous) => {
                // Older provider envelopes can omit event time. Preserve the
                // existing SID-fenced registry and grant handling without
                // accepting an unproven ordering in the durable trail;
                // the definitive provider snapshot resolves it on reconciliation.
            }
            Ok(ParticipantObservation::MissingAdmission) => {
                // A pre-migration credential has no durable subject. Keep
                // authorization and cleanup behavior but do not invent one.
            }
            Ok(ParticipantObservation::Stale | ParticipantObservation::HistoricalDeparture) => {
                // Do not repopulate the registry from a durable tombstone,
                // but a verified current room may still contain a stale
                // credential. Reassert current grants without treating it
                // as a new accepted join.
                match manager.resolve_existing(&binding.call_id).await {
                    Ok(Some(current))
                        if current.id == binding.id
                            && current.termination_requested_at_ms.is_none() =>
                    {
                        reassert_only = true;
                    }
                    Ok(_) => return WebhookEffectOutcome::Stale,
                    Err(_) => return WebhookEffectOutcome::Retryable("call_binding_unavailable"),
                }
            }
            Err(error) => {
                warn!(call_id = %binding.call_id, %error, "failed to persist participant join");
                return WebhookEffectOutcome::Retryable("call_participant_observation_failed");
            }
        }
        if manager.router().binding_id(&binding.call_id) != Some(binding.id) {
            return WebhookEffectOutcome::Stale;
        }
    }
    let disposition = if reassert_only {
        SidObservationDisposition::Applied
    } else {
        register_participant_from_join(state, env, &observed_sids)
    };
    match disposition {
        SidObservationDisposition::RoomRotationPending => {
            WebhookEffectOutcome::Retryable("room_sid_rotation_pending")
        }
        SidObservationDisposition::StaleSid => WebhookEffectOutcome::Completed,
        SidObservationDisposition::Applied => {
            if reassert_voice_grants_on_join(
                state,
                &env.room.name,
                &env.participant.identity,
                binding.map(|binding| binding.id),
            )
            .await
                == ReassertOutcome::RetryableFailure
            {
                warn!(room = %env.room.name, call.id = %call_id_field, "asking LiveKit to retry participant_joined after a transient failure");
                WebhookEffectOutcome::Retryable("voice_grant_reassert_failed")
            } else {
                WebhookEffectOutcome::Completed
            }
        }
    }
}

/// A caller that has not proved possession of the selected SFU's secret
/// must not learn whether a call is absent, active, or temporarily unroutable
/// from the response status. Keep failure details in server-side telemetry.
fn reject_unverified_webhook(outcome: WebhookOutcome) -> StatusCode {
    record_webhook_outcome(TenantLabel::UNKNOWN, WebhookEventType::Unknown, outcome);
    StatusCode::UNAUTHORIZED
}

fn record_webhook_outcome(tenant: TenantLabel, event: WebhookEventType, outcome: WebhookOutcome) {
    add_webhook_event(1, tenant, event, outcome);
}

fn add_webhook_event(
    count: u64,
    tenant: TenantLabel,
    event: WebhookEventType,
    outcome: WebhookOutcome,
) {
    waddle_xmpp::counter_add!(
        "waddle.call.webhook.events",
        "1",
        "LiveKit webhook ingestion events by event type, outcome and tenant.",
        count,
        event,
        outcome,
        tenant,
    );
}

/// `add(0)` the reachable (event, outcome) webhook series so a fresh
/// pod exports them before the first delivery of a deploy (#1436):
/// `LiveKitWebhookRejections` reads the failure outcomes via
/// `increase()` and would otherwise evaluate to no-data. Only the
/// combinations the handler can actually emit are registered — a
/// delivery that fails verification is never typed, and routing failures
/// before verification are also untyped. Only the `unknown` tenant series is
/// registered (see `register_call_setup_counters`): the alerts read this
/// family through `sum(...)`, and a tenant's own series appears with its
/// first delivery.
pub(crate) fn register_webhook_counters() {
    for outcome in [
        WebhookOutcome::SignatureFailed,
        WebhookOutcome::DecodeFailed,
        WebhookOutcome::RetryableFailure,
    ] {
        add_webhook_event(0, TenantLabel::UNKNOWN, WebhookEventType::Unknown, outcome);
    }
    for event in [
        WebhookEventType::ParticipantJoined,
        WebhookEventType::ParticipantLeft,
        WebhookEventType::ParticipantConnectionAborted,
        WebhookEventType::RoomFinished,
        WebhookEventType::Other,
    ] {
        for outcome in [
            WebhookOutcome::Received,
            WebhookOutcome::Duplicate,
            WebhookOutcome::RetryableFailure,
            WebhookOutcome::PermanentFailure,
        ] {
            add_webhook_event(0, TenantLabel::UNKNOWN, event, outcome);
        }
    }
}

fn observed_sids_for_participant(env: &ParticipantEnvelope) -> ObservedCallSids {
    ObservedCallSids {
        room_sid: env.room.sid.clone(),
        participant_sid: env.participant.sid.clone(),
        media_generation: env.participant.attributes.media_generation,
        binding_id: env.participant.attributes.binding_id,
        // Envelope `createdAt` (unix seconds) orders redelivered joins
        // against already-learned sids (#1612 review round 12).
        observed_event_at: env
            .created_at
            .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0)),
    }
}

fn observed_sids_for_room(env: &RoomEnvelope) -> ObservedCallSids {
    ObservedCallSids {
        room_sid: env.room.sid.clone(),
        participant_sid: None,
        media_generation: None,
        binding_id: None,
        observed_event_at: env
            .created_at
            .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0)),
    }
}

/// LiveKit orders events only to whole seconds. An event timestamp in the
/// admission's second cannot tell whether that admission preceded the event.
/// An absent timestamp proves no ordering at all. In either case the periodic
/// grace-based reconciliation, not this webhook, may end the binding.
fn event_after_admission(created_at: Option<i64>, last_admitted_at_ms: i64) -> bool {
    created_at.is_some_and(|seconds| seconds > last_admitted_at_ms.div_euclid(1000))
}

async fn process_bound_room_finished(
    state: &WebSocketState,
    env: &RoomEnvelope,
    binding: &CallBinding,
) -> WebhookEffectOutcome {
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return WebhookEffectOutcome::Retryable("call_binding_unavailable");
    };
    let Some(room_sid) = env.room.sid.as_ref() else {
        return WebhookEffectOutcome::Permanent("missing_room_sid");
    };
    if !event_after_admission(env.created_at, binding.last_admitted_at_ms) {
        // A later admission may still be joining the provider. Keep the
        // binding; fresh reconciliation can confirm its end.
        return WebhookEffectOutcome::Stale;
    }
    if binding.observed_room_sid.as_ref() != Some(room_sid) {
        // A delayed finish for an old same-name room cannot end this
        // incarnation, even when both calls used the same endpoint.
        return WebhookEffectOutcome::Stale;
    }
    let Some(provider) = manager.router().bound_sfu(&binding.call_id, binding.id) else {
        return WebhookEffectOutcome::Retryable("livekit_executor_unavailable");
    };
    if !provider
        .service
        .participants_for_call(&binding.call_id)
        .is_empty()
    {
        return WebhookEffectOutcome::Stale;
    }
    let snapshot = match manager
        .participant_snapshot_for_call(&binding.call_id, binding.id)
        .await
    {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return WebhookEffectOutcome::Stale,
        Err(_) => return WebhookEffectOutcome::Retryable("call_participant_snapshot_failed"),
    };
    match provider
        .teardown_executor
        .confirm_room_absent(AdminCallSite::WebhookTeardown, &binding.call_id, binding.id)
        .await
    {
        Ok(true) => {}
        Ok(false) => return WebhookEffectOutcome::Stale,
        Err(error) => {
            warn!(call_id = %binding.call_id, %error, "could not confirm bound SFU room finished");
            return WebhookEffectOutcome::Retryable("provider_presence_unknown");
        }
    }
    if !provider
        .service
        .participants_for_call(&binding.call_id)
        .is_empty()
    {
        return WebhookEffectOutcome::Stale;
    }
    // The terminal CAS also appends any owed exact MUC advertisement
    // sweep in the owning tenant database. No room actor (local or
    // remote) must remain available for the provider-confirmed end.
    match manager
        .end_observed_room(
            &binding.call_id,
            binding.id,
            room_sid,
            binding.last_admitted_at_ms,
            &snapshot,
        )
        .await
    {
        Ok(_) => WebhookEffectOutcome::Completed,
        Err(error) => {
            warn!(call_id = %binding.call_id, %error, "failed to end exact verified room binding");
            WebhookEffectOutcome::Retryable("call_binding_end_failed")
        }
    }
}

async fn enqueue_muji_room_sweep(
    state: &WebSocketState,
    room_jid: &BareJid,
    room_sid: &RoomSid,
) -> Result<(), CallTeardownOutboxError> {
    let call_id = match CallId::try_new(room_jid.to_string()) {
        Ok(call_id) => call_id,
        Err(error) => {
            warn!(
                room = %room_jid,
                %error,
                "could not model room-finished survivor sweep as a typed teardown intent"
            );
            return Ok(());
        }
    };
    let intent = CallTeardownIntent {
        binding_id: None,
        call_id,
        target: TeardownTarget::MujiRoomSweep {
            expected_admission_ms: None,
            room_jid: room_jid.clone(),
        },
        generation: None,
        occupant: None,
        unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
        room_sid: Some(room_sid.clone()),
        session: None,
    };
    if let Err(error) = crate::call_teardown_outbox::enqueue_for_call(state, intent).await {
        warn!(
            room = %room_jid,
            room_sid = %room_sid.as_str(),
            %error,
            "failed to persist owner-gated room-finished survivor sweep; keeping webhook retryable and retrying asynchronously"
        );
        return Err(error);
    }
    Ok(())
}

fn register_participant_from_join(
    state: &WebSocketState,
    env: &ParticipantEnvelope,
    observed_sids: &ObservedCallSids,
) -> SidObservationDisposition {
    let Some(sfu) = state.deps.protocol.sfu.as_ref() else {
        return SidObservationDisposition::Applied;
    };
    let Ok(call_id) = CallId::try_new(env.room.name.clone()) else {
        return SidObservationDisposition::Applied;
    };
    let Ok(full_jid) = env.participant.identity.parse::<FullJid>() else {
        return SidObservationDisposition::Applied;
    };
    let disposition = sfu.register_call_participant_observed(
        &call_id,
        &waddle_sfu::Identity::from_jid(full_jid),
        observed_sids,
    );
    if disposition == SidObservationDisposition::StaleSid {
        increment_call_teardown_stale_dropped();
    }
    disposition
}

/// How often the reconciliation backstop polls LiveKit for the true
/// participant set of every active call. Frequent enough that a ghost
/// left by a lost `participant_left`/`room_finished` webhook clears
/// within ~a minute; infrequent enough that the `ListParticipants`
/// fan-out is negligible even with many concurrent calls.
const RECONCILE_INTERVAL: StdDuration = StdDuration::from_secs(60);

/// `true` when `call_id` is a MUC (Muji) room JID and therefore has
/// MUC presence to clear. A MUC room is `localpart@muc.domain`, so we
/// require both the `@` (a bare *domain-only* string like `c-abc123`
/// is a valid JID but is not a room) and a successful `BareJid` parse
/// (a 1:1 scoped id `<initiator-bare>::<sid>` has a `::`-bearing domain
/// part that fails to parse). 1:1 ids are still cleared from the SFU
/// registry by the reconciler; they just carry no MUC `<presence/>`.
fn is_muc_call(call_id: &str) -> bool {
    call_id.contains('@') && call_id.parse::<BareJid>().is_ok()
}

/// Spawn the periodic SFU ghost-reconciliation task. Drives
/// [`SfuReconciler::reconcile_active_calls`] on an interval and clears
/// the MUC Muji presence of any participant LiveKit no longer reports —
/// the safety net for a `participant_left`/`room_finished` webhook
/// whose delivery (and all retries) were lost. No-op until the first
/// tick after [`RECONCILE_INTERVAL`].
pub fn spawn_reconciliation_task(state: Arc<WebSocketState>, reconciler: Arc<dyn SfuReconciler>) {
    let grace = chrono::Duration::seconds(RECONCILE_GRACE_SECONDS);
    tokio::spawn(async move {
        // Owned by the loop so the non-occupant confirmation streaks
        // survive across ticks.
        let mut non_occupant_streaks = super::sfu_voice_reconcile::NonOccupantStreaks::default();
        let mut ticker = tokio::time::interval(RECONCILE_INTERVAL);
        // Drop the immediate first tick `interval` yields so we don't
        // reconcile at boot before any call exists.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            reconcile_once(
                &state,
                reconciler.as_ref(),
                grace,
                &mut non_occupant_streaks,
            )
            .await;
        }
    });
}

/// One reconciliation pass: sweep registry ghosts via the reconciler,
/// then repair each swept MUC advertisement without repeating the already
/// completed SFU departure or revoking a successor's credentials.
async fn reconcile_once(
    state: &WebSocketState,
    reconciler: &dyn SfuReconciler,
    grace: chrono::Duration,
    non_occupant_streaks: &mut super::sfu_voice_reconcile::NonOccupantStreaks,
) {
    let started = std::time::Instant::now();
    let manager = state.deps.app_state.call_binding_manager();
    let scope = if let Some(manager) = manager {
        match manager.refresh_reconciliation_scope().await {
            Ok(scope) => Some(Arc::new(scope)),
            Err(error) => {
                warn!(%error, "could not refresh durable call bindings for reconciliation");
                return;
            }
        }
    } else {
        None
    };
    let bindings_at_start: std::collections::HashMap<_, _> = manager
        .map(|manager| {
            use waddle_sfu::SfuService;
            manager
                .router()
                .active_calls()
                .into_iter()
                .filter_map(|id| {
                    manager
                        .router()
                        .binding_id(&id)
                        .map(|binding_id| (id, binding_id))
                })
                .collect()
        })
        .unwrap_or_default();
    // Never sweep a failed tenant's stale projection. Successful refresh
    // of other tenants is sufficient for their scoped provider pass.
    let summary = match scope.as_ref() {
        Some(scope) => {
            reconciler
                .reconcile_active_calls_matching(grace, scope.clone())
                .await
        }
        None => reconciler.reconcile_active_calls(grace).await,
    };
    waddle_xmpp::telemetry::call::record_reconcile_pass_duration(started.elapsed().as_secs_f64());
    waddle_xmpp::telemetry::call::add_reconcile_rooms_examined(summary.rooms_examined);
    waddle_xmpp::telemetry::call::add_reconcile_rooms_adopted(summary.rooms_adopted);
    waddle_xmpp::telemetry::call::add_reconcile_rooms_swept(summary.rooms_swept);
    waddle_xmpp::telemetry::call::add_reconcile_occupancy_failures(summary.occupancy_failures);
    waddle_xmpp::telemetry::call::add_reconcile_foreign_rooms_dropped(
        summary.foreign_rooms_dropped,
    );
    if !summary.swept.is_empty() {
        info!(
            count = summary.swept.len(),
            "SFU reconciliation swept ghost participants; clearing MUC Muji presence"
        );
        for (call_id, identity) in summary.swept {
            if is_muc_call(call_id.as_str()) {
                let Ok(room_jid) = call_id.as_str().parse::<BareJid>() else {
                    continue;
                };
                let binding_id = bindings_at_start.get(&call_id).copied();
                if let Some(manager) = manager {
                    match manager.resolve_existing(&call_id).await {
                        Ok(Some(binding)) if Some(binding.id) == binding_id => {}
                        _ => continue,
                    }
                }
                if let WebhookEffectOutcome::Retryable(reason) =
                    clear_muji_presence_only_bound(state, &room_jid, identity.as_jid(), binding_id)
                        .await
                {
                    warn!(room = %room_jid, reason, "ghost sweep owes actor-only Muji cleanup; queueing its distinct retry");
                    let _ = enqueue_muji_presence_clear_only(
                        state,
                        &room_jid,
                        identity.as_jid(),
                        binding_id,
                    )
                    .await;
                }
            }
        }
    }
    super::sfu_voice_reconcile::reconcile_voice_grants(
        state,
        reconciler,
        non_occupant_streaks,
        |call_id| scope.as_ref().is_none_or(|scope| scope(call_id)),
    )
    .await;
}

async fn process_participant_left(
    state: &WebSocketState,
    env: &ParticipantEnvelope,
    binding: Option<&CallBinding>,
    connected: bool,
    first_seen: Option<DateTime<Utc>>,
) -> WebhookEffectOutcome {
    let mut observed_sids = observed_sids_for_participant(env);
    let departure_observed_at = first_seen.or(observed_sids.observed_event_at);
    let mut stale = false;
    if let (Some(binding), Some(manager)) = (
        binding.filter(|_| connected),
        state.deps.app_state.call_binding_manager(),
    ) {
        let Ok(full_jid) = env.participant.identity.parse::<FullJid>() else {
            return WebhookEffectOutcome::Permanent("invalid_participant_jid");
        };
        let identity = waddle_sfu::Identity::from_jid(full_jid);
        let attributes = &env.participant.attributes;
        if let (true, Some(jti_hash)) = (
            attributes.binding_id == Some(binding.id),
            attributes.jti_hash.as_ref(),
        ) {
            let Some(provider) = manager.router().bound_sfu(&binding.call_id, binding.id) else {
                return WebhookEffectOutcome::Retryable("revocation_writer_unavailable");
            };
            // A redelivery can outlive the SFU's local issuance history.
            provider.service.stage_departed_credential_revocation(
                &binding.call_id,
                binding.id,
                &identity,
                jti_hash,
                departure_observed_at.unwrap_or_else(Utc::now),
            );
        }
        // Connection-aborted events do not prove media participation.
        // Duplicate observations can still retry the projection cleanup.
        match manager
            .observe_participant_left(
                binding,
                &identity,
                &observed_sids,
                ParticipantLeaveReason::Left,
            )
            .await
        {
            Ok(
                ParticipantObservation::Applied
                | ParticipantObservation::Duplicate
                | ParticipantObservation::MissingAdmission
                | ParticipantObservation::Ambiguous,
            ) => {}
            Ok(ParticipantObservation::Stale | ParticipantObservation::HistoricalDeparture) => {
                // A retry may arrive after a successor has joined. Skip
                // local cleanup and still check the staged revocation.
                stale = true;
            }
            Err(error) => {
                warn!(call_id = %binding.call_id, %error, "failed to persist participant departure");
                return WebhookEffectOutcome::Retryable("call_participant_observation_failed");
            }
        }
    }
    // Use the first verified delivery as the mint cutoff across retries.
    // Keep the original provider timestamp for the audit observation above.
    if binding.is_some() {
        observed_sids.observed_event_at = departure_observed_at;
    }
    let outcome = if stale {
        WebhookEffectOutcome::Stale
    } else {
        process_participant_left_for_identity_bound(
            state,
            &env.room.name,
            &env.participant.identity,
            Some(&observed_sids),
            binding.map(|binding| binding.id),
        )
        .await
    };
    if !matches!(
        outcome,
        WebhookEffectOutcome::Completed | WebhookEffectOutcome::Stale
    ) {
        return outcome;
    }
    let (Some(binding), Some(manager)) = (binding, state.deps.app_state.call_binding_manager())
    else {
        return outcome;
    };
    let (Some(provider), Ok(jid)) = (
        manager.router().bound_sfu(&binding.call_id, binding.id),
        env.participant.identity.parse::<FullJid>(),
    ) else {
        return WebhookEffectOutcome::Retryable("revocation_writer_unavailable");
    };
    let identity = waddle_sfu::Identity::from_jid(jid);
    if !provider
        .service
        .wait_for_revocation_persistence(&binding.call_id, &identity)
        .await
    {
        return WebhookEffectOutcome::Retryable("revocation_not_committed");
    }
    if outcome == WebhookEffectOutcome::Stale {
        return outcome;
    }
    let Some(room_sid) = env.room.sid.as_ref() else {
        return outcome;
    };
    // A participant departure can also prove a natural end when the
    // exact observed provider room has already disappeared. Never infer
    // that from an empty local registry or a stale departure alone.
    let binding = match manager.resolve_existing(&binding.call_id).await {
        Ok(Some(current))
            if current.id == binding.id
                && current.last_admitted_at_ms == binding.last_admitted_at_ms =>
        {
            current
        }
        Ok(_) => return outcome,
        Err(_) => return WebhookEffectOutcome::Retryable("call_binding_unavailable"),
    };
    if binding.observed_room_sid.as_ref() != Some(room_sid)
        || !event_after_admission(env.created_at, binding.last_admitted_at_ms)
    {
        return outcome;
    }
    let Some(provider) = manager.router().bound_sfu(&binding.call_id, binding.id) else {
        return WebhookEffectOutcome::Retryable("livekit_executor_unavailable");
    };
    if !provider
        .service
        .participants_for_call(&binding.call_id)
        .is_empty()
    {
        return outcome;
    }
    let snapshot = match manager
        .participant_snapshot_for_call(&binding.call_id, binding.id)
        .await
    {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return outcome,
        Err(_) => return WebhookEffectOutcome::Retryable("call_participant_snapshot_failed"),
    };
    match provider
        .teardown_executor
        .confirm_room_absent(AdminCallSite::WebhookTeardown, &binding.call_id, binding.id)
        .await
    {
        Ok(true) => {}
        Ok(false) => return outcome,
        Err(error) => {
            warn!(call_id = %binding.call_id, %error, "could not confirm bound SFU room absent after final departure");
            return WebhookEffectOutcome::Retryable("provider_presence_unknown");
        }
    }
    if !provider
        .service
        .participants_for_call(&binding.call_id)
        .is_empty()
    {
        return outcome;
    }
    match manager
        .end_observed_room(
            &binding.call_id,
            binding.id,
            room_sid,
            binding.last_admitted_at_ms,
            &snapshot,
        )
        .await
    {
        Ok(_) => outcome,
        Err(error) => {
            warn!(call_id = %binding.call_id, %error, "failed to end exact observed call after final departure");
            WebhookEffectOutcome::Retryable("call_binding_end_failed")
        }
    }
}

/// Shared cleanup implementation used by both the
/// `ParticipantLeft` / `ParticipantConnectionAborted` arms and the
/// `RoomFinished` survivor sweep. Takes the raw identity string so
/// the survivor sweep (which iterates `Identity` values out of the
/// SFU registry) can call it with the same shape.
/// Whether a `participant_joined` delivery was fully handled, or could
/// not be enforced and should be retried by LiveKit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReassertOutcome {
    /// Grants were converged, or no MUC authorization applies to this
    /// participant. Nothing a retry would improve.
    Handled,
    /// This node structurally cannot resolve the room — its actor is
    /// claimed by another replica. Retrying would 5xx roughly half of
    /// all joins in a two-replica cluster for a condition that is not a
    /// failure, so the delivery is acknowledged and convergence is left
    /// to [`reconcile_voice_grants`] on the owning node.
    UnenforceableHere,
    /// A transient failure (the local actor flaked) left grants
    /// possibly stale. The delivery is NOT acknowledged so LiveKit's
    /// retry can repair it — without this the up-front dedupe record
    /// would make the failure permanent.
    RetryableFailure,
}

/// Re-derive a just-joined participant's XEP-0045 voice and push it to
/// the SFU, so the permissions LiveKit granted from their token match
/// the room's current authorization state.
///
/// This is the enforcement point for stale tokens: LiveKit reads
/// grants off the JWT at join and self-hosted deployments never
/// invalidate an already-minted token when permissions change, so
/// without this a token minted before a demotion still admits its
/// holder with publish rights until it expires.
///
/// Only MUC (Muji) rooms participate — a 1:1 call's room name is a
/// scoped call id, not a room JID, and 1:1 peers have no role model.
///
/// A participant LiveKit reports as joined who is NOT a current
/// occupant is evicted rather than downgraded: they hold a token for a
/// room they no longer belong to (a voluntary leave followed by a
/// LiveKit reconnect reaches no other teardown path, because the
/// registry-based sweeps only chase participants LiveKit has already
/// dropped).
///
/// Every branch that cannot establish the caller's voice logs at WARN:
/// this is the only enforcement point against stale tokens, so a
/// silent skip would be indistinguishable from success. Notably the
/// room actor may be claimed by another cluster node, in which case
/// this node cannot resolve the role at all.
async fn reassert_voice_grants_on_join(
    state: &WebSocketState,
    room_name: &str,
    identity: &str,
    binding_id: Option<CallBindingId>,
) -> ReassertOutcome {
    let Ok(full_jid) = identity.parse::<FullJid>() else {
        // Permanent: retrying cannot make this parse.
        warn!(
            room = %room_name,
            "LiveKit participant identity is not a valid full JID; cannot re-assert media grants",
        );
        return ReassertOutcome::Handled;
    };
    // Use the shared classifier: a domain-only id like `c-abc123`
    // parses as a valid `BareJid` without being a room.
    if !is_muc_call(room_name) {
        // 1:1 scoped call id — no MUC roles apply.
        return ReassertOutcome::Handled;
    }
    let Ok(room_jid) = room_name.parse::<BareJid>() else {
        return ReassertOutcome::Handled;
    };
    use crate::server::routes::websocket::muc_call_sfu::{
        enforce_current_voice_grants_bound, GrantEnforcement,
    };
    match enforce_current_voice_grants_bound(state, &room_jid, &full_jid, binding_id).await {
        GrantEnforcement::Applied
        | GrantEnforcement::EvictedNonOccupant
        | GrantEnforcement::SfuNotConfigured => ReassertOutcome::Handled,
        GrantEnforcement::NoLocalRoomActor => {
            // `GetRoom` only consults THIS process's room map, so a
            // room claimed by another cluster node also answers
            // `Ok(None)`. Webhooks arrive through one load-balanced
            // URL across replicas, so this is the common case, NOT
            // evidence that the participant is unauthorized —
            // evicting here would eject legitimate occupants from
            // roughly every join that lands on a non-owning node.
            // Absence of a local actor means "cannot determine"
            // locally; #1594 routes the re-assert to the room's claim
            // owner instead.
            super::livekit_grant_relay::reassert_on_claim_owner(state, &room_jid, &full_jid).await
        }
        GrantEnforcement::LookupFailed => {
            // The lookup failed transiently, so this node could not
            // resolve the occupant's role. Deliberately NOT an
            // eviction — the participant is probably legitimate — but
            // a stale token goes unenforced on this path, so LiveKit
            // is asked to retry. The shared core already logged the
            // failure WARN with the underlying error; a second line
            // here would double-count the event in log-based alerting.
            ReassertOutcome::RetryableFailure
        }
    }
}

#[cfg(test)]
async fn process_participant_left_for_identity(
    state: &WebSocketState,
    room_name: &str,
    identity: &str,
    observed_sids: Option<&ObservedCallSids>,
) -> WebhookEffectOutcome {
    process_participant_left_for_identity_bound(state, room_name, identity, observed_sids, None)
        .await
}

async fn process_participant_left_for_identity_bound(
    state: &WebSocketState,
    room_name: &str,
    identity: &str,
    observed_sids: Option<&ObservedCallSids>,
    binding_id: Option<CallBindingId>,
) -> WebhookEffectOutcome {
    let full_jid = match identity.parse::<FullJid>() {
        Ok(full_jid) => full_jid,
        Err(error) => {
            warn!(
                identity = %identity,
                room = %room_name,
                %error,
                "LiveKit participant identity is not a valid full JID; skipping cleanup",
            );
            return WebhookEffectOutcome::Permanent("invalid_participant_jid");
        }
    };
    if let Ok(room_jid) = room_name.parse::<BareJid>() {
        let outcome = clear_muji_presence_for_departure_bound(
            state,
            &room_jid,
            &full_jid,
            DepartureEvidence {
                observed_sids,
                // The durable admission outcome already excludes historical
                // media. The current provider admission may survive an XMPP
                // reload, so use provider SID evidence rather than assuming
                // the XMPP occupancy generation is still the same.
                occupant: None,
                unbound: waddle_sfu::UnboundOccupantPolicy::Keep,
                session: None,
                binding_id,
            },
        )
        .await;
        if outcome == WebhookEffectOutcome::Stale {
            increment_call_teardown_stale_dropped();
        }
        return outcome;
    }

    let call_id = match CallId::try_new(room_name.to_owned()) {
        Ok(call_id) => call_id,
        Err(error) => {
            warn!(
                room = %room_name,
                identity = %identity,
                %error,
                "LiveKit room name is neither a MUC bare JID nor a valid raw call id; skipping cleanup",
            );
            return WebhookEffectOutcome::Permanent("invalid_call_id");
        }
    };

    if let Some(manager) = state.deps.app_state.call_binding_manager() {
        if manager.router().binding_id(&call_id) != binding_id || binding_id.is_none() {
            return WebhookEffectOutcome::Stale;
        }
    }
    debug!(
        room = %room_name,
        identity = %identity,
        "LiveKit room name is not a MUC bare JID; clearing SFU registry by raw call id",
    );
    if matches!(
        note_participant_left_by_call_id(state, &call_id, &full_jid, observed_sids),
        Some(TeardownDisposition::StaleSid)
    ) {
        increment_call_teardown_stale_dropped();
        return WebhookEffectOutcome::Stale;
    }
    WebhookEffectOutcome::Completed
}

#[cfg(test)]
mod tests {
    use super::super::muc_muji_clear::clear_muji_presence_only;
    use super::*;
    use crate::server::routes::webhook_delivery::DatabaseWebhookDeliveryStore;
    use crate::server::routes::websocket::get_room_actor;
    use crate::server::routes::websocket::handlers::iq::handle_iq;
    use crate::server::routes::websocket::test_state::{
        create_test_websocket_state_with_extension_manager, empty_extension_manager,
        TestStateOverrides,
    };
    use crate::server::routes::websocket::tests::{
        create_test_server_owner_session, create_test_websocket_state_with_calls,
        create_test_websocket_state_with_sfu, snapshot_room, EmptyCallAdmin, RecordingSfu,
    };
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use base64::Engine;
    use jsonwebtoken::{encode, EncodingKey, Header};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::io;
    use std::sync::Mutex;

    use waddle_sfu::{
        Identity, MediaCapabilities, ObservedCallSids, ParticipantInfo, ParticipantSid, RoomInfo,
        RoomSid, SfuService, TeardownDisposition,
    };
    use waddle_xmpp::muc::room_actor::UpsertMujiPresence;
    use waddle_xmpp::protocol::ConnectionPhase;
    use waddle_xmpp::xep::xep0167::MediaKind;
    use waddle_xmpp::xep::xep0272::{Creator, Muji, MujiContent};

    #[test]
    fn webhook_ingress_budget_bounds_both_rate_and_concurrent_lookups() {
        let budget = WebhookIngressBudget::new(2, 1);
        let now = Instant::now();
        let first = budget.try_enter_at(now).expect("first request");
        assert!(budget.try_enter_at(now).is_none(), "in-flight bound");
        drop(first);
        drop(budget.try_enter_at(now).expect("second request"));
        assert!(budget.try_enter_at(now).is_none(), "per-window bound");
        assert!(budget
            .try_enter_at(now + StdDuration::from_secs(1))
            .is_some());
    }

    #[tokio::test]
    async fn webhook_ingress_rejects_overload_before_dispatching_lookup_work() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tower::ServiceExt;

        let dispatched = Arc::new(AtomicUsize::new(0));
        let budget = Arc::new(WebhookIngressBudget::new(1, 1));
        let calls = Arc::clone(&dispatched);
        let app = Router::new()
            .route(
                "/",
                post(move || {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            )
            .layer(middleware::from_fn_with_state(
                budget,
                admit_webhook_ingress,
            ));
        let request = |auth: &str| {
            Request::builder()
                .method("POST")
                .uri("/")
                .header(axum::http::header::AUTHORIZATION, auth)
                .body(axum::body::Body::empty())
                .expect("fixture request")
        };
        assert_eq!(
            app.clone()
                .oneshot(request("malformed"))
                .await
                .expect("reply")
                .status(),
            StatusCode::UNAUTHORIZED
        );
        // A compact, syntactically valid fixture JWT reaches the handler;
        // this test does not authenticate it or select a real room.
        assert_eq!(
            app.clone()
                .oneshot(request("Bearer a.b.c"))
                .await
                .expect("reply")
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.oneshot(request("Bearer d.e.f"))
                .await
                .expect("reply")
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(dispatched.load(Ordering::SeqCst), 1);
    }

    #[derive(Clone, Default)]
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("capture buffer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = CaptureWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    struct FixedSummaryReconciler {
        summary: Mutex<Option<waddle_sfu::ReconcilePassSummary>>,
    }

    impl waddle_sfu::SfuReconciler for FixedSummaryReconciler {
        fn reconcile_active_calls(&self, _: chrono::Duration) -> waddle_sfu::ReconcileFuture<'_> {
            Box::pin(async move {
                self.summary
                    .lock()
                    .expect("summary lock")
                    .take()
                    .unwrap_or_default()
            })
        }

        fn live_participants<'a>(
            &'a self,
            _: &'a CallId,
        ) -> waddle_sfu::LiveParticipantsFuture<'a> {
            Box::pin(async { Some(Vec::new()) })
        }
    }

    type AdminFuture<'a, T> = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<T, waddle_sfu::SfuError>> + Send + 'a>,
    >;

    fn webhook_sfu_config() -> waddle_sfu::SfuConfig {
        waddle_sfu::SfuConfig {
            api_key: waddle_sfu::ApiKey::new("APItestkey"),
            api_secret: waddle_sfu::ApiSecret::from_text("super-secret-secret-32-bytes-min")
                .expect("API secret"),
            webhook_secret: waddle_sfu::ApiSecret::from_text("super-secret-secret-32-bytes-min")
                .expect("webhook secret"),
            ws_url: waddle_sfu::WebsocketUrl::try_new("wss://livekit.test/".parse().expect("URL"))
                .expect("WebSocket URL"),
            turn_host: waddle_sfu::TurnHost::new("turn.test"),
            turn_tls_port: 443,
            turn_udp_port: 3478,
            turn_shared_secret: waddle_sfu::TurnSharedSecret::from_text("turn-secret"),
            token_ttl: chrono::Duration::seconds(3600),
            turn_ttl: chrono::Duration::seconds(3600),
        }
    }

    struct CachedMediaAdmin {
        participant: waddle_sfu::LiveParticipant,
        probes: std::sync::atomic::AtomicUsize,
        removals: std::sync::atomic::AtomicUsize,
    }

    impl waddle_sfu::LiveKitAdmin for CachedMediaAdmin {
        fn list_rooms(&self, _site: AdminCallSite) -> AdminFuture<'_, Vec<waddle_sfu::ListedRoom>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn remove_participant<'a>(
            &'a self,
            _site: AdminCallSite,
            _: &'a CallId,
            _: &'a Identity,
        ) -> AdminFuture<'a, ()> {
            self.removals
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn delete_room<'a>(&'a self, _site: AdminCallSite, _: &'a CallId) -> AdminFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn update_participant<'a>(
            &'a self,
            _site: AdminCallSite,
            _: &'a CallId,
            _: &'a Identity,
            _: MediaCapabilities,
        ) -> AdminFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn room_publications<'a>(
            &'a self,
            _: AdminCallSite,
            _: &'a CallId,
        ) -> AdminFuture<'a, Vec<waddle_sfu::ParticipantPublications>> {
            panic!("unexpected call publication listing")
        }

        fn mute_published_track<'a>(
            &'a self,
            _: AdminCallSite,
            _: &'a CallId,
            _: &'a Identity,
            _: &'a waddle_sfu::TrackSid,
        ) -> AdminFuture<'a, waddle_sfu::TrackMuteOutcome> {
            panic!("unexpected track mute")
        }

        fn room_occupancy<'a>(
            &'a self,
            _site: AdminCallSite,
            _: &'a CallId,
        ) -> AdminFuture<'a, waddle_sfu::RoomOccupancy> {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(waddle_sfu::RoomOccupancy {
                    waddle: vec![self.participant.clone()],
                    foreign: 0,
                })
            })
        }
    }

    pub(super) fn signed_webhook_headers(secret: &[u8], body: &[u8]) -> HeaderMap {
        let mut hasher = Sha256::new();
        hasher.update(body);
        let claims = json!({
            "sha256": BASE64_STANDARD.encode(hasher.finalize()),
            "exp": (chrono::Utc::now() + chrono::Duration::seconds(60)).timestamp(),
            "iat": chrono::Utc::now().timestamp(),
        });
        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(secret),
        )
        .expect("sign test webhook");
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}")
                .parse()
                .expect("valid auth header"),
        );
        headers
    }

    /// The default tenant's webhook ledger: the one every delivery of a
    /// single-tenant test state runs against.
    fn default_ledger(state: &WebSocketState) -> Arc<DatabaseWebhookDeliveryStore> {
        let runtime = state
            .deps
            .app_state
            .tenant_runtime(state.default_tenant().tenant_id())
            .expect("the default tenant has a runtime");
        Arc::clone(runtime.webhook_deliveries())
    }

    fn active_muji() -> Muji {
        Muji::with_contents(vec![MujiContent::new(
            "audio",
            Creator::Initiator,
            MediaKind::Audio,
        )])
    }

    /// #1436 acceptance for the webhook family: a pod that has received
    /// no deliveries still exports every reachable (event, outcome)
    /// series at 0, so `LiveKitWebhookRejections` reads 0, not no-data.
    #[tokio::test(flavor = "current_thread")]
    async fn registration_exports_reachable_webhook_series_at_zero() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        register_webhook_counters();

        for (event, outcome) in [
            ("unknown", "signature_failed"),
            ("unknown", "decode_failed"),
            ("unknown", "retryable_failure"),
            ("participant_joined", "received"),
            ("participant_left", "received"),
            ("participant_connection_aborted", "received"),
            ("room_finished", "received"),
            ("other", "received"),
            ("room_finished", "duplicate"),
            ("participant_left", "retryable_failure"),
            ("participant_left", "permanent_failure"),
        ] {
            assert_eq!(
                metrics.counter_sum(
                    "waddle.call.webhook.events",
                    &[("event", event), ("outcome", outcome)]
                ),
                Some(0),
                "webhook series ({event}, {outcome}) missing from startup zero-registration"
            );
        }
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn failed_tenant_refresh_does_not_skip_healthy_voice_reconciliation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ScopeProbe {
            healthy: CallId,
            unavailable: CallId,
            scans: AtomicUsize,
            voices: AtomicUsize,
        }

        impl waddle_sfu::SfuReconciler for ScopeProbe {
            fn reconcile_active_calls(
                &self,
                _: chrono::Duration,
            ) -> waddle_sfu::ReconcileFuture<'_> {
                panic!("strict bindings require scoped reconciliation");
            }

            fn reconcile_active_calls_matching<'a>(
                &'a self,
                _: chrono::Duration,
                includes: Arc<dyn Fn(&CallId) -> bool + Send + Sync>,
            ) -> waddle_sfu::ReconcileFuture<'a> {
                Box::pin(async move {
                    assert!(includes(&self.healthy));
                    assert!(!includes(&self.unavailable));
                    self.scans.fetch_add(1, Ordering::SeqCst);
                    waddle_sfu::ReconcilePassSummary::default()
                })
            }

            fn live_participants<'a>(
                &'a self,
                call_id: &'a CallId,
            ) -> waddle_sfu::LiveParticipantsFuture<'a> {
                Box::pin(async move {
                    assert_eq!(call_id, &self.healthy);
                    self.voices.fetch_add(1, Ordering::SeqCst);
                    Some(Vec::new())
                })
            }
        }

        let manifest = |tenant: &str| {
            serde_json::from_value(serde_json::json!({
                "tenantId": tenant,
                "hostnames": [tenant],
                "admins": [],
                "calls": {"enabled": true},
            }))
            .expect("tenant manifest")
        };
        let config = webhook_sfu_config();
        let descriptor =
            crate::call_binding::ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key)
                .expect("provider descriptor");
        let provider = Arc::new(waddle_sfu::TenantSfu::new(Arc::new(
            waddle_sfu::LiveKitSfu::with_admin(config, Arc::new(EmptyCallAdmin)),
        )));
        let (state, _, manager) = crate::test_support::websocket_state_with_durable_calls(
            descriptor,
            provider,
            &manifest("example.com"),
            None,
        )
        .await;
        let healthy = CallId::try_new("healthy@muc.example.com").expect("call");
        let unavailable = CallId::try_new("unavailable@muc.unavailable.example").expect("call");
        let room_jid = healthy.as_str().parse().expect("room");
        let alice: FullJid = "alice@example.com/web".parse().expect("JID");
        let session = create_test_server_owner_session(state.as_ref(), "alice").await;
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        manager
            .admit(&healthy, true)
            .await
            .expect("healthy binding");
        // Only the original tenant has its own services/database. The
        // second manifest therefore fails refresh without affecting it.
        crate::test_support::reload_tenants(
            state.as_ref(),
            &[manifest("example.com"), manifest("unavailable.example")],
        );
        assert!(
            manager.refresh().await.is_err(),
            "unavailable tenant storage"
        );

        let probe = ScopeProbe {
            healthy,
            unavailable,
            scans: AtomicUsize::new(0),
            voices: AtomicUsize::new(0),
        };
        let mut streaks = super::super::sfu_voice_reconcile::NonOccupantStreaks::default();
        reconcile_once(
            state.as_ref(),
            &probe,
            chrono::Duration::zero(),
            &mut streaks,
        )
        .await;
        assert_eq!(probe.scans.load(Ordering::SeqCst), 1);
        assert_eq!(probe.voices.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn polling_cached_media_under_a_newer_xmpp_seat_does_not_create_retirement() {
        let call = CallId::try_new("polling-is-not-takeover@muc.example.com").expect("call");
        let alice: FullJid = "alice@example.com/web".parse().expect("JID");
        let identity = Identity::from_jid(alice.clone());
        let cached_generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let current_generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let admin = Arc::new(CachedMediaAdmin {
            participant: waddle_sfu::LiveParticipant {
                jti_hash: None,
                binding_id: None,
                identity: identity.clone(),
                participant_sid: Some(ParticipantSid::try_new("PA_cached").expect("SID")),
                media_generation: Some(cached_generation),
            },
            probes: std::sync::atomic::AtomicUsize::new(0),
            removals: std::sync::atomic::AtomicUsize::new(0),
        });
        let config = webhook_sfu_config();
        let sfu = Arc::new(waddle_sfu::LiveKitSfu::with_admin(
            config,
            admin.clone() as Arc<_>,
        ));
        let state = create_test_websocket_state_with_sfu(sfu.clone()).await;
        let session = create_test_server_owner_session(state.as_ref(), "alice").await;
        sfu.register_call_participant_with_session(
            &call,
            &identity,
            &waddle_sfu::SessionBinding::try_new("cached-session").expect("session"),
            cached_generation,
        );
        let room_jid = call.as_str().parse().expect("room JID");
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: current_generation,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        let mut streaks = super::super::sfu_voice_reconcile::NonOccupantStreaks::default();
        reconcile_once(
            state.as_ref(),
            sfu.as_ref(),
            chrono::Duration::seconds(120),
            &mut streaks,
        )
        .await;
        assert!(
            admin.probes.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "actual provider reconciliation must run"
        );
        assert_eq!(admin.removals.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            state
                .deps
                .protocol
                .call_teardown_outbox
                .queue_stats()
                .await
                .expect("stats")
                .queued_count,
            0
        );
        assert_eq!(
            sfu.participant_occupant_session(&call, &identity),
            Some(cached_generation)
        );
        assert_eq!(
            snapshot_room(state.as_ref(), &room_jid)
                .await
                .room
                .session_generation(&alice),
            Some(current_generation)
        );
    }

    #[tokio::test]
    async fn ghost_summary_clears_a_reloaded_actor_without_repeating_sfu_departure() {
        let recorder = Arc::new(RecordingSfu::default());
        let mut state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let probe =
            waddle_sfu::LiveKitSfu::with_admin(webhook_sfu_config(), Arc::new(EmptyCallAdmin));
        Arc::get_mut(&mut state)
            .expect("unique state")
            .deps
            .protocol
            .call_teardown_executor = Some(probe.teardown_executor().into());
        let session = create_test_server_owner_session(state.as_ref(), "alice").await;
        let room_jid: BareJid = "ghost-summary-reload@muc.example.com"
            .parse()
            .expect("room");
        let alice: FullJid = "alice@example.com/web".parse().expect("JID");
        let actor_generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: actor_generation,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        get_room_actor(state.as_ref(), &room_jid)
            .await
            .expect("actor")
            .ask(UpsertMujiPresence {
                sender_jid: alice.clone(),
                occupant: None,
                muji: active_muji(),
            })
            .await
            .expect("Muji update")
            .expect("occupant update");
        // The SFU already removed the old cached media. Its summary names
        // the identity, not the reloaded actor's current generation.
        let reconciler = FixedSummaryReconciler {
            summary: Mutex::new(Some(waddle_sfu::ReconcilePassSummary {
                swept: vec![(
                    CallId::try_new(room_jid.to_string()).expect("call"),
                    Identity::from_jid(alice.clone()),
                )],
                ..waddle_sfu::ReconcilePassSummary::default()
            })),
        };
        let mut streaks = super::super::sfu_voice_reconcile::NonOccupantStreaks::default();
        reconcile_once(
            state.as_ref(),
            &reconciler,
            chrono::Duration::zero(),
            &mut streaks,
        )
        .await;
        let room = snapshot_room(state.as_ref(), &room_jid).await.room;
        assert_eq!(room.session_generation(&alice), Some(actor_generation));
        assert!(room.muji_for_session("alice", &alice).is_none());
        assert!(
            recorder.note_snapshot().is_empty(),
            "actor-only cleanup must never repeat SFU departure bookkeeping"
        );
        assert!(
            recorder.snapshot().is_empty(),
            "actor-only cleanup cannot unregister provider media"
        );
    }

    async fn assert_cold_owner_provider_media_preserves_the_call_thread(target_is_live: bool) {
        let recorder = Arc::new(RecordingSfu::default());
        let mut state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let room_jid: BareJid = "cold-owner-live-media@muc.example.com"
            .parse()
            .expect("room");
        let alice: FullJid = "alice@example.com/web".parse().expect("JID");
        let identity = Identity::from_jid(alice.clone());
        let generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let admin = Arc::new(CachedMediaAdmin {
            participant: waddle_sfu::LiveParticipant {
                jti_hash: None,
                binding_id: None,
                identity: if target_is_live {
                    identity.clone()
                } else {
                    Identity::from_jid("bob@example.com/phone".parse().expect("other live JID"))
                },
                participant_sid: Some(ParticipantSid::try_new("PA_live_on_provider").expect("SID")),
                media_generation: Some(generation),
            },
            probes: std::sync::atomic::AtomicUsize::new(0),
            removals: std::sync::atomic::AtomicUsize::new(0),
        });
        let probe =
            waddle_sfu::LiveKitSfu::with_admin(webhook_sfu_config(), admin.clone() as Arc<_>);
        Arc::get_mut(&mut state)
            .expect("unique state")
            .deps
            .protocol
            .call_teardown_executor = Some(probe.teardown_executor().into());
        let session = create_test_server_owner_session(state.as_ref(), "alice").await;
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: generation,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        get_room_actor(state.as_ref(), &room_jid)
            .await
            .expect("actor")
            .ask(UpsertMujiPresence {
                sender_jid: alice.clone(),
                occupant: None,
                muji: active_muji(),
            })
            .await
            .expect("Muji update")
            .expect("occupant update");
        state.deps.protocol.call_threads.insert(
            room_jid.clone(),
            crate::server::routes::websocket::ActiveCallThread {
                anchor_origin_id: "cold-live-anchor".to_owned(),
                initiator: alice.to_bare(),
                media: waddle_xmpp::xep::CallThreadMedia::audio_only(),
                started: chrono::Utc::now(),
                thread_id: "cold-live-thread".to_owned(),
            },
        );
        let call = CallId::try_new(room_jid.to_string()).expect("call");
        assert!(
            !recorder.has_call_participant(&call, &identity),
            "the owner cache is cold"
        );
        let outcome = clear_muji_presence_only(state.as_ref(), &room_jid, &alice).await;
        assert_eq!(
            outcome,
            if target_is_live {
                WebhookEffectOutcome::Stale
            } else {
                WebhookEffectOutcome::Completed
            }
        );
        assert_eq!(admin.probes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(admin.removals.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            snapshot_room(state.as_ref(), &room_jid)
                .await
                .room
                .muji_for_session("alice", &alice)
                .is_some(),
            target_is_live
        );
        assert!(state.deps.protocol.call_threads.contains_key(&room_jid));
        assert!(recorder.note_snapshot().is_empty());
        assert!(recorder.snapshot().is_empty());
        assert_eq!(
            state
                .deps
                .protocol
                .call_teardown_outbox
                .queue_stats()
                .await
                .expect("stats")
                .queued_count,
            0
        );
    }

    #[tokio::test]
    async fn cold_owner_ghost_cleanup_preserves_provider_live_media_and_its_call_thread() {
        assert_cold_owner_provider_media_preserves_the_call_thread(true).await;
    }

    #[tokio::test]
    async fn cold_owner_other_live_identity_keeps_the_thread_while_ghost_muji_is_cleared() {
        assert_cold_owner_provider_media_preserves_the_call_thread(false).await;
    }

    #[tokio::test]
    async fn ghost_summary_without_a_local_actor_queues_only_actor_cleanup() {
        let recorder = Arc::new(RecordingSfu::default());
        let mut state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let probe =
            waddle_sfu::LiveKitSfu::with_admin(webhook_sfu_config(), Arc::new(EmptyCallAdmin));
        Arc::get_mut(&mut state)
            .expect("unique state")
            .deps
            .protocol
            .call_teardown_executor = Some(probe.teardown_executor().into());
        let room_jid: BareJid = "ghost-summary-foreign@muc.example.com"
            .parse()
            .expect("room");
        let alice: FullJid = "alice@example.com/web".parse().expect("JID");
        let reconciler = FixedSummaryReconciler {
            summary: Mutex::new(Some(waddle_sfu::ReconcilePassSummary {
                swept: vec![(
                    CallId::try_new(room_jid.to_string()).expect("call"),
                    Identity::from_jid(alice.clone()),
                )],
                ..waddle_sfu::ReconcilePassSummary::default()
            })),
        };
        let mut streaks = super::super::sfu_voice_reconcile::NonOccupantStreaks::default();
        reconcile_once(
            state.as_ref(),
            &reconciler,
            chrono::Duration::zero(),
            &mut streaks,
        )
        .await;
        let jobs = state
            .deps
            .protocol
            .call_teardown_outbox
            .claim_due(8)
            .await
            .expect("queued cleanup");
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].intent.target,
            TeardownTarget::MujiPresenceClearOnly {
                room_jid,
                departed: alice
            }
        );
        assert!(recorder.note_snapshot().is_empty());
        assert!(recorder.snapshot().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconcile_pass_summary_emits_duration_and_room_counters() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state_with_sfu(Arc::new(RecordingSfu::default())).await;
        let reconciler = FixedSummaryReconciler {
            summary: Mutex::new(Some(waddle_sfu::ReconcilePassSummary {
                swept: Vec::new(),
                rooms_examined: 3,
                rooms_adopted: 2,
                rooms_swept: 1,
                occupancy_failures: 4,
                foreign_rooms_dropped: 5,
            })),
        };
        let mut streaks = super::super::sfu_voice_reconcile::NonOccupantStreaks::default();

        reconcile_once(
            state.as_ref(),
            &reconciler,
            chrono::Duration::zero(),
            &mut streaks,
        )
        .await;

        assert_eq!(
            metrics.histogram_count("waddle.call.reconcile.pass_duration", &[]),
            Some(1)
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.reconcile.rooms_examined", &[]),
            Some(3)
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.reconcile.rooms_adopted", &[]),
            Some(2)
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.reconcile.rooms_swept", &[]),
            Some(1)
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.reconcile.occupancy_failures", &[]),
            Some(4)
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.reconcile.foreign_rooms_dropped", &[]),
            Some(5)
        );
        assert_eq!(
            metrics.metric_unit("waddle.call.reconcile.pass_duration"),
            Some("s".to_owned())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn duplicate_webhook_emits_debug_log_and_counter() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(CaptureWriter(buffer.clone()))
                .finish(),
        );
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("call fixture has SFU")
            .webhook_secret_for_room(None)
            .expect("call fixture SFU has a webhook secret")
            .as_bytes()
            .to_vec();
        let body = serde_json::to_vec(&json!({
            "event": "participant_left",
            "id": "EV_duplicate_metric",
            "room": { "name": "alice@example.com::duplicate-call" },
            "participant": { "identity": "alice@example.com/web" }
        }))
        .expect("serialize webhook body");
        let headers = signed_webhook_headers(&secret, &body);

        let first = livekit_webhook_handler(
            Extension(state.clone()),
            headers.clone(),
            Bytes::from(body.clone()),
        )
        .await
        .into_response();
        let duplicate = livekit_webhook_handler(Extension(state), headers, Bytes::from(body))
            .await
            .into_response();

        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(duplicate.status(), StatusCode::OK);
        assert_eq!(
            recorder.note_snapshot().len(),
            1,
            "a completed duplicate must not run participant-left effects twice"
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.webhook.events", &[("outcome", "received")]),
            Some(1)
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.webhook.events", &[("outcome", "duplicate")]),
            Some(1)
        );
        assert_eq!(
            metrics.metric_unit("waddle.call.webhook.events"),
            Some("1".to_string())
        );
        let logs = String::from_utf8(buffer.lock().expect("capture buffer lock").clone())
            .expect("captured logs are UTF-8");
        assert!(
            logs.contains("LiveKit webhook duplicate; dropping"),
            "{logs}"
        );
        assert!(logs.contains("\"level\":\"DEBUG\""), "{logs}");
        assert!(logs.contains("EV_duplicate_metric"), "{logs}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn room_finished_survivor_sweep_forwards_only_room_sid() {
        let recorder = Arc::new(RecordingSfu::default());
        let survivor_jid: FullJid = "bob@example.com/phone".parse().expect("survivor jid");
        recorder.set_participants(vec![Identity::from_jid(survivor_jid.clone())]);
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("call fixture has SFU")
            .webhook_secret_for_room(None)
            .expect("call fixture SFU has a webhook secret")
            .as_bytes()
            .to_vec();
        let body = serde_json::to_vec(&json!({
            "event": "room_finished",
            "id": "EV_room_finished_sid",
            "room": {
                "name": "alice@example.com::room-finished",
                "sid": "RM_finished"
            }
        }))
        .expect("serialize webhook body");
        let headers = signed_webhook_headers(&secret, &body);

        let response = livekit_webhook_handler(Extension(state), headers, Bytes::from(body))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let notes = recorder.note_with_sids_snapshot();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].1.as_jid(), &survivor_jid);
        assert_eq!(
            notes[0].2.room_sid,
            Some(RoomSid::try_new("RM_finished").expect("room sid"))
        );
        assert_eq!(notes[0].2.participant_sid, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn room_finished_on_bare_room_with_empty_local_registry_enqueues_owner_gated_sweep() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("call fixture has SFU")
            .webhook_secret_for_room(None)
            .expect("call fixture SFU has a webhook secret")
            .as_bytes()
            .to_vec();
        let body = serde_json::to_vec(&json!({
            "event": "room_finished",
            "id": "EV_room_finished_enqueue",
            "room": {
                "name": "empty-room@muc.example.com",
                "sid": "RM_enqueue"
            }
        }))
        .expect("serialize webhook body");
        let headers = signed_webhook_headers(&secret, &body);

        let response =
            livekit_webhook_handler(Extension(state.clone()), headers, Bytes::from(body))
                .await
                .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(recorder.note_with_sids_snapshot().is_empty());
        let jobs = state
            .deps
            .protocol
            .call_teardown_outbox
            .claim_due(8)
            .await
            .expect("claim room sweep");
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].intent.target,
            crate::call_teardown_outbox::TeardownTarget::MujiRoomSweep {
                expected_admission_ms: None,
                room_jid: "empty-room@muc.example.com".parse().expect("room jid"),
            }
        );
        assert_eq!(
            jobs[0].intent.room_sid,
            Some(RoomSid::try_new("RM_enqueue").expect("room sid"))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn room_finished_on_bare_room_with_local_survivor_keeps_immediate_sweep() {
        let recorder = Arc::new(RecordingSfu::default());
        let survivor_jid: FullJid = "bob@example.com/phone".parse().expect("survivor jid");
        recorder.set_participants(vec![Identity::from_jid(survivor_jid.clone())]);
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("call fixture has SFU")
            .webhook_secret_for_room(None)
            .expect("call fixture SFU has a webhook secret")
            .as_bytes()
            .to_vec();
        let body = serde_json::to_vec(&json!({
            "event": "room_finished",
            "id": "EV_room_finished_immediate",
            "room": {
                "name": "occupied-room@muc.example.com",
                "sid": "RM_immediate"
            }
        }))
        .expect("serialize webhook body");
        let headers = signed_webhook_headers(&secret, &body);

        let response =
            livekit_webhook_handler(Extension(state.clone()), headers, Bytes::from(body))
                .await
                .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let notes = recorder.note_with_sids_snapshot();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].1.as_jid(), &survivor_jid);
        assert_eq!(
            notes[0].2.room_sid,
            Some(RoomSid::try_new("RM_immediate").expect("room sid"))
        );
        let queued = state
            .deps
            .protocol
            .call_teardown_outbox
            .claim_due(8)
            .await
            .expect("claim queued work");
        assert!(
            queued.into_iter().all(|job| !matches!(
                job.intent.target,
                crate::call_teardown_outbox::TeardownTarget::MujiRoomSweep { .. }
            )),
            "local survivors should be swept immediately, not via a deferred room sweep"
        );
    }

    #[tokio::test]
    async fn processing_delivery_redelivery_runs_effects_and_completes() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let store = default_ledger(&state);
        assert!(matches!(
            store
                .observe(
                    &WebhookEventId::try_new("EV_processing_redelivery").expect("test event id")
                )
                .await
                .expect("seed processing delivery"),
            WebhookDeliveryObservation::Processing { .. }
        ));
        let body = serde_json::to_vec(&json!({
            "event": "participant_left",
            "id": "EV_processing_redelivery",
            "room": { "name": "alice@example.com::processing-call" },
            "participant": { "identity": "alice@example.com/web" }
        }))
        .expect("serialize webhook body");
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("recording SFU")
            .webhook_secret_for_room(None)
            .expect("fixture webhook secret")
            .as_bytes()
            .to_vec();
        let response = livekit_webhook_handler(
            Extension(state),
            signed_webhook_headers(&secret, &body),
            Bytes::from(body),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(recorder.note_snapshot().len(), 1);
        assert_eq!(
            store
                .status(
                    &WebhookEventId::try_new("EV_processing_redelivery").expect("test event id")
                )
                .await
                .expect("delivery status"),
            Some(WebhookDeliveryObservation::Done)
        );
        assert_eq!(
            store
                .attempt_count(
                    &WebhookEventId::try_new("EV_processing_redelivery").expect("test event id")
                )
                .await
                .expect("attempt count"),
            Some(2)
        );
    }

    #[tokio::test]
    async fn retryable_participant_left_stays_processing_then_completes_on_retry() {
        let alice_occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let first_recorder = Arc::new(RecordingSfu::default());
        let first_state = create_test_websocket_state_with_sfu(first_recorder).await;
        first_state.deps.protocol.room_registry.kill();
        first_state
            .deps
            .protocol
            .room_registry
            .wait_for_shutdown()
            .await;

        let store = default_ledger(&first_state);
        let first_state_pool = Arc::clone(&first_state.deps.app_state.db_pool);
        let body = serde_json::to_vec(&json!({
            "event": "participant_left",
            "id": "EV_retryable_participant_left",
            "room": { "name": "retryable@muc.example.com", "sid": "RM_retryable" },
            "participant": {
                "identity": "alice@example.com/web",
                "sid": "PA_retryable",
                "attributes": { "waddle.occupancy_generation": alice_occupancy_session.to_string() }
            }
        }))
        .expect("serialize webhook body");
        let first_secret = first_state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("recording SFU")
            .webhook_secret_for_room(None)
            .expect("fixture webhook secret")
            .as_bytes()
            .to_vec();
        let first_response = livekit_webhook_handler(
            Extension(first_state),
            signed_webhook_headers(&first_secret, &body),
            Bytes::from(body.clone()),
        )
        .await
        .into_response();

        assert_eq!(first_response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(matches!(
            store
                .status(
                    &WebhookEventId::try_new("EV_retryable_participant_left")
                        .expect("test event id")
                )
                .await
                .expect("processing status"),
            Some(WebhookDeliveryObservation::Processing { .. })
        ));
        assert_eq!(
            store
                .attempt_count(
                    &WebhookEventId::try_new("EV_retryable_participant_left")
                        .expect("test event id")
                )
                .await
                .expect("first attempt count"),
            Some(1)
        );

        let retry_recorder = Arc::new(RecordingSfu::default());
        // The retry runs on a fresh node over the same tenant database, so it
        // finds the first attempt's `processing` row.
        let retry_state = create_test_websocket_state_with_extension_manager(
            empty_extension_manager().await,
            TestStateOverrides {
                db_pool: Some(Arc::clone(&first_state_pool)),
                call_sfu: Some(retry_recorder.clone()),
                ..TestStateOverrides::default()
            },
        )
        .await;
        let session = crate::server::routes::websocket::tests::create_test_server_owner_session(
            retry_state.as_ref(),
            "alice",
        )
        .await;
        let room_jid: BareJid = "retryable@muc.example.com".parse().expect("room JID");
        let alice: FullJid = "alice@example.com/web".parse().expect("full JID");
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            retry_state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: alice_occupancy_session,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        let retry_secret = retry_state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("recording SFU")
            .webhook_secret_for_room(None)
            .expect("fixture webhook secret")
            .as_bytes()
            .to_vec();
        let retry_response = livekit_webhook_handler(
            Extension(retry_state),
            signed_webhook_headers(&retry_secret, &body),
            Bytes::from(body),
        )
        .await
        .into_response();

        assert_eq!(retry_response.status(), StatusCode::OK);
        assert_eq!(retry_recorder.note_snapshot().len(), 1);
        assert_eq!(
            store
                .status(
                    &WebhookEventId::try_new("EV_retryable_participant_left")
                        .expect("test event id")
                )
                .await
                .expect("done status"),
            Some(WebhookDeliveryObservation::Done)
        );
        assert_eq!(
            store
                .attempt_count(
                    &WebhookEventId::try_new("EV_retryable_participant_left")
                        .expect("test event id")
                )
                .await
                .expect("retry attempt count"),
            Some(2)
        );
    }

    #[tokio::test]
    async fn absent_room_actor_enqueues_muji_clear_and_completes_delivery() {
        let generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let store = default_ledger(&state);
        let body = serde_json::to_vec(&json!({
            "event": "participant_left",
            "id": "EV_absent_room_actor",
            "room": {
                "name": "room@muc.example.com",
                "sid": "RM_absent_actor"
            },
            "participant": {
                "identity": "alice@example.com/web",
                "sid": "PA_absent_actor",
                "attributes": { "waddle.occupancy_generation": generation.to_string() }
            }
        }))
        .expect("serialize webhook body");
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("recording SFU")
            .webhook_secret_for_room(None)
            .expect("fixture webhook secret")
            .as_bytes()
            .to_vec();

        let response = livekit_webhook_handler(
            Extension(state.clone()),
            signed_webhook_headers(&secret, &body),
            Bytes::from(body),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(recorder.note_snapshot().len(), 1);
        assert_eq!(
            store
                .status(&WebhookEventId::try_new("EV_absent_room_actor").expect("test event id"))
                .await
                .expect("delivery status"),
            Some(WebhookDeliveryObservation::Done)
        );
        assert!(
            state
                .deps
                .protocol
                .call_teardown_outbox
                .has_pending_muji_presence_clear(
                    &CallId::try_new("room@muc.example.com").expect("room call id"),
                    None,
                    &"alice@example.com/web"
                        .parse::<FullJid>()
                        .expect("full jid"),
                )
                .await
                .expect("pending presence clear query"),
            "missing owner-gated Muji clear fallback intent"
        );
    }

    #[tokio::test]
    async fn permanent_bad_participant_jid_is_acknowledged_and_completed() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let store = default_ledger(&state);
        let body = serde_json::to_vec(&json!({
            "event": "participant_left",
            "id": "EV_permanent_bad_jid",
            "room": { "name": "alice@example.com::bad-jid-call" },
            "participant": { "identity": "not a jid" }
        }))
        .expect("serialize webhook body");
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("recording SFU")
            .webhook_secret_for_room(None)
            .expect("fixture webhook secret")
            .as_bytes()
            .to_vec();
        let response = livekit_webhook_handler(
            Extension(state),
            signed_webhook_headers(&secret, &body),
            Bytes::from(body),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(recorder.note_snapshot().is_empty());
        assert_eq!(
            store
                .status(&WebhookEventId::try_new("EV_permanent_bad_jid").expect("test event id"))
                .await
                .expect("delivery status"),
            Some(WebhookDeliveryObservation::Done)
        );
        assert_eq!(
            store
                .attempt_count(
                    &WebhookEventId::try_new("EV_permanent_bad_jid").expect("test event id")
                )
                .await
                .expect("attempt count"),
            Some(1)
        );
    }

    #[tokio::test]
    async fn signed_undecodable_webhook_records_decode_failure() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state_with_calls().await;
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("call fixture has SFU")
            .webhook_secret_for_room(None)
            .expect("call fixture SFU has a webhook secret")
            .as_bytes()
            .to_vec();
        let body = b"{not-json";
        let headers = signed_webhook_headers(&secret, body);

        let response = livekit_webhook_handler(Extension(state), headers, Bytes::from_static(body))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            metrics.counter_sum(
                "waddle.call.webhook.events",
                &[("outcome", "decode_failed")]
            ),
            Some(1)
        );
        assert_eq!(
            metrics.counter_sum(
                "waddle.call.webhook.events",
                &[("outcome", "signature_failed")]
            ),
            Some(0)
        );
    }

    /// #1452: every accepted delivery must be countable by *what*
    /// LiveKit sent, not just whether we took it, and must leave one
    /// disposition line carrying the shared call correlation id.
    #[tokio::test(flavor = "current_thread")]
    async fn accepted_webhook_counts_by_event_type_and_logs_one_disposition_line() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_max_level(tracing::Level::INFO)
                .with_writer(CaptureWriter(buffer.clone()))
                .finish(),
        );
        let state = create_test_websocket_state_with_calls().await;
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("call fixture has SFU")
            .webhook_secret_for_room(None)
            .expect("call fixture SFU has a webhook secret")
            .as_bytes()
            .to_vec();
        let body = serde_json::to_vec(&json!({
            "event": "participant_joined",
            "id": "EV_disposition",
            "room": { "name": "general@muc.example.com" },
            "participant": { "identity": "alice@example.com/web" }
        }))
        .expect("serialize webhook body");
        let headers = signed_webhook_headers(&secret, &body);

        let response = livekit_webhook_handler(Extension(state), headers, Bytes::from(body))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            metrics.counter_sum(
                "waddle.call.webhook.events",
                &[("event", "participant_joined"), ("outcome", "received")]
            ),
            Some(1)
        );
        // The event dimension is what makes "LiveKit stopped sending
        // participant_left" detectable; a bare outcome count cannot.
        assert_eq!(
            metrics
                .counter_sum(
                    "waddle.call.webhook.events",
                    &[("event", "participant_left")]
                )
                .unwrap_or(0),
            0
        );

        let logs = String::from_utf8(buffer.lock().expect("capture buffer lock").clone())
            .expect("captured logs are UTF-8");
        let correlation =
            waddle_sfu::CallCorrelationId::for_room_name("general@muc.example.com").to_string();
        assert!(logs.contains("LiveKit webhook accepted"), "{logs}");
        assert!(logs.contains("participant_joined"), "{logs}");
        assert!(logs.contains("EV_disposition"), "{logs}");
        assert!(logs.contains(&correlation), "{logs}");
    }

    /// A delivery that never decoded has no knowable event type, so it
    /// must land on the reserved `unknown` bucket rather than silently
    /// inheriting a neighbour's dimension.
    #[tokio::test(flavor = "current_thread")]
    async fn undecodable_webhook_counts_under_the_unknown_event_type() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state_with_calls().await;
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("call fixture has SFU")
            .webhook_secret_for_room(None)
            .expect("call fixture SFU has a webhook secret")
            .as_bytes()
            .to_vec();
        let body = b"{not-json";
        let headers = signed_webhook_headers(&secret, body);

        let response = livekit_webhook_handler(Extension(state), headers, Bytes::from_static(body))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            metrics.counter_sum(
                "waddle.call.webhook.events",
                &[("event", "unknown"), ("outcome", "decode_failed")]
            ),
            Some(1)
        );
    }

    #[test]
    fn webhook_event_type_maps_every_modelled_payload_kind() {
        let env = ParticipantEnvelope {
            created_at: None,
            id: None,
            room: waddle_sfu::RoomInfo {
                name: "r".into(),
                sid: None,
            },
            participant: waddle_sfu::ParticipantInfo {
                identity: "alice@example.com/web".into(),
                sid: None,
                state: None,
                attributes: waddle_sfu::ParticipantAttributes::default(),
            },
        };
        assert_eq!(
            webhook_event_type(&LiveKitWebhookEvent::ParticipantJoined(env.clone())).value(),
            "participant_joined"
        );
        assert_eq!(
            webhook_event_type(&LiveKitWebhookEvent::ParticipantLeft(env.clone())).value(),
            "participant_left"
        );
        assert_eq!(
            webhook_event_type(&LiveKitWebhookEvent::ParticipantConnectionAborted(env)).value(),
            "participant_connection_aborted"
        );
        assert_eq!(
            webhook_event_type(&LiveKitWebhookEvent::Other).value(),
            "other"
        );
    }

    #[test]
    fn webhook_room_name_is_none_for_unmodelled_payloads() {
        assert_eq!(webhook_room_name(&LiveKitWebhookEvent::Other), None);
    }

    #[test]
    fn is_muc_call_distinguishes_room_jids_from_scoped_1to1_ids() {
        // MUC (Muji) call ids are bare room JIDs → have presence.
        assert!(is_muc_call("general@muc.waddle.social"));
        assert!(is_muc_call("team-standup@muc.waddle.social"));
        // 1:1 scoped ids (`<initiator-bare>::<sid>`) are not valid
        // JIDs (the `::` lands in the domain part) → no MUC presence.
        assert!(!is_muc_call("alice@waddle.social::c-abc123"));
        assert!(!is_muc_call("c-abc123"));
    }

    /// Cross-node seam (#1594): the shared enforcement helper must
    /// distinguish "no actor in this process" from every authoritative
    /// answer, because the webhook forwards exactly that case to the
    /// room's claim owner. It must neither push grants nor evict on
    /// absence — absence is "cannot determine", not authorization
    /// evidence.
    #[tokio::test]
    async fn grant_enforcement_reports_missing_local_room_actor_without_side_effects() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let room_jid: BareJid = "claimed-elsewhere@muc.example.com"
            .parse()
            .expect("room jid");
        let full_jid: FullJid = "alice@example.com/web".parse().expect("full jid");

        let outcome = crate::server::routes::websocket::muc_call_sfu::enforce_current_voice_grants(
            state.as_ref(),
            &room_jid,
            &full_jid,
        )
        .await;

        assert_eq!(
            outcome,
            crate::server::routes::websocket::muc_call_sfu::GrantEnforcement::NoLocalRoomActor
        );
        assert!(
            recorder.update_snapshot().is_empty(),
            "no grants may be pushed without an authoritative occupant answer"
        );
        assert!(
            recorder.snapshot().is_empty(),
            "an absent local actor must never evict"
        );
    }

    /// The owner-side executor for a relayed re-assert reuses this
    /// helper, so it must push the seated occupant's voice-derived
    /// grants exactly like the same-node webhook path.
    #[tokio::test]
    async fn grant_enforcement_pushes_grants_for_seated_occupant() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let session = crate::server::routes::websocket::tests::create_test_server_owner_session(
            state.as_ref(),
            "alice",
        )
        .await;
        let room_jid: BareJid = "grants-here@muc.example.com".parse().expect("room jid");
        let alice: FullJid = "alice@example.com/web".parse().expect("full jid");
        let alice_occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: alice_occupancy_session,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;

        let outcome = crate::server::routes::websocket::muc_call_sfu::enforce_current_voice_grants(
            state.as_ref(),
            &room_jid,
            &alice,
        )
        .await;

        assert_eq!(
            outcome,
            crate::server::routes::websocket::muc_call_sfu::GrantEnforcement::Applied
        );
        let updates = recorder.update_snapshot();
        assert_eq!(updates.len(), 1, "exactly one grant push expected");
        assert_eq!(updates[0].0.as_str(), room_jid.to_string());
        assert_eq!(updates[0].1.as_livekit_identity(), alice.to_string());
        assert!(
            !updates[0].2.is_listen_only(),
            "a seated occupant with voice must not be downgraded to listen-only"
        );
        assert!(
            recorder.snapshot().is_empty(),
            "occupants are never evicted"
        );
    }

    /// A LOCAL actor answering "not an occupant" is authoritative, so
    /// the shared helper evicts — same contract as the pre-#1594
    /// webhook path, now also reachable via the relay.
    #[tokio::test]
    async fn grant_enforcement_evicts_non_occupant_when_local_actor_is_authoritative() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let session = crate::server::routes::websocket::tests::create_test_server_owner_session(
            state.as_ref(),
            "alice",
        )
        .await;
        let room_jid: BareJid = "evictions@muc.example.com".parse().expect("room jid");
        let alice: FullJid = "alice@example.com/web".parse().expect("full jid");
        let alice_occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: alice_occupancy_session,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        let bob: FullJid = "bob@example.com/phone".parse().expect("full jid");

        let outcome = crate::server::routes::websocket::muc_call_sfu::enforce_current_voice_grants(
            state.as_ref(),
            &room_jid,
            &bob,
        )
        .await;

        assert_eq!(
            outcome,
            crate::server::routes::websocket::muc_call_sfu::GrantEnforcement::EvictedNonOccupant
        );
        assert!(
            recorder.update_snapshot().is_empty(),
            "a non-occupant gets evicted, never granted"
        );
        let evictions = recorder.snapshot();
        assert_eq!(evictions.len(), 1);
        assert_eq!(evictions[0].1.as_livekit_identity(), bob.to_string());
    }

    #[tokio::test]
    async fn participant_left_scoped_1to1_call_id_cleans_sfu_registry() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let call_id = "alice@example.com::dm-1128";
        let departed = "bob@example.com/phone";

        process_participant_left_for_identity(state.as_ref(), call_id, departed, None).await;

        let notes = recorder.note_snapshot();
        assert_eq!(
            notes.len(),
            1,
            "participant-left must use local-only SFU cleanup"
        );
        assert_eq!(notes[0].0.as_str(), call_id);
        assert_eq!(notes[0].1.as_livekit_identity(), departed);
        assert!(
            recorder.snapshot().is_empty(),
            "participant-left webhook must not call the admin-evict unregister path"
        );
    }

    #[tokio::test]
    async fn participant_left_scoped_1to1_threads_observed_sids_to_sfu() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let call_id = "alice@example.com::dm-observed";
        let departed = "bob@example.com/phone";
        let observed_sids = ObservedCallSids {
            binding_id: None,
            media_generation: None,
            observed_event_at: None,
            room_sid: Some(RoomSid::try_new("RM_observed").expect("room sid")),
            participant_sid: Some(ParticipantSid::try_new("PA_observed").expect("participant sid")),
        };

        process_participant_left_for_identity(
            state.as_ref(),
            call_id,
            departed,
            Some(&observed_sids),
        )
        .await;

        let notes = recorder.note_with_sids_snapshot();
        assert_eq!(notes.len(), 1, "participant-left must note exactly once");
        assert_eq!(notes[0].0.as_str(), call_id);
        assert_eq!(notes[0].1.as_livekit_identity(), departed);
        assert_eq!(notes[0].2, observed_sids);
        assert!(
            recorder.snapshot().is_empty(),
            "participant-left webhook must not call the admin-evict unregister path"
        );
    }

    #[tokio::test]
    async fn participant_joined_reregisters_unknown_participant_with_observed_sids() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let media_generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let env = ParticipantEnvelope {
            created_at: None,
            id: Some("EV_joined_observed".to_owned()),
            room: RoomInfo {
                name: "alice@example.com::dm-observed".to_owned(),
                sid: Some(RoomSid::try_new("RM_joined").expect("room sid")),
            },
            participant: ParticipantInfo {
                identity: "bob@example.com/phone".to_owned(),
                sid: Some(ParticipantSid::try_new("PA_joined").expect("participant sid")),
                state: None,
                attributes: waddle_sfu::ParticipantAttributes {
                    jti_hash: None,
                    binding_id: None,
                    media_generation: Some(media_generation),
                },
            },
        };
        let observed_sids = observed_sids_for_participant(&env);

        assert_eq!(
            register_participant_from_join(state.as_ref(), &env, &observed_sids),
            SidObservationDisposition::Applied
        );

        let observations = recorder.registered_with_sids_snapshot();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].0.as_str(), env.room.name);
        assert_eq!(
            observations[0].1.as_livekit_identity(),
            env.participant.identity
        );
        assert_eq!(observations[0].2, observed_sids);
        assert_eq!(observations[0].2.media_generation, Some(media_generation));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn participant_joined_room_rotation_pending_returns_service_unavailable() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_writer(CaptureWriter(buffer.clone()))
                .finish(),
        );
        let recorder = Arc::new(RecordingSfu::default());
        recorder.set_register_disposition(SidObservationDisposition::RoomRotationPending);
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("recording SFU")
            .webhook_secret_for_room(None)
            .expect("fixture webhook secret")
            .as_bytes()
            .to_vec();
        let body = serde_json::to_vec(&json!({
            "event": "participant_joined",
            "id": "EV_room_rotation_pending",
            "room": {
                "name": "alice@example.com::dm-rotation",
                "sid": "RM_new"
            },
            "participant": {
                "identity": "bob@example.com/phone",
                "sid": "PA_new"
            }
        }))
        .expect("serialize joined webhook body");
        let store = default_ledger(&state);

        let response = livekit_webhook_handler(
            Extension(state),
            signed_webhook_headers(&secret, &body),
            Bytes::from(body),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            matches!(
                store
                    .status(
                        &WebhookEventId::try_new("EV_room_rotation_pending")
                            .expect("test event id")
                    )
                    .await
                    .expect("processing status"),
                Some(WebhookDeliveryObservation::Processing { .. })
            ),
            "the pending join must remain eligible for LiveKit redelivery"
        );
        assert!(
            recorder.registered_with_sids_snapshot().is_empty(),
            "a join awaiting room rotation must not mutate participant registration"
        );
        let logs = String::from_utf8(buffer.lock().expect("capture buffer lock").clone())
            .expect("captured logs are UTF-8");
        assert!(logs.contains("room_sid_rotation_pending"), "{logs}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn participant_joined_stale_disposition_is_a_noop_and_counted() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let recorder = Arc::new(RecordingSfu::default());
        recorder.set_note_disposition(TeardownDisposition::StaleSid);
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let env = ParticipantEnvelope {
            created_at: None,
            id: Some("EV_joined_stale".to_owned()),
            room: RoomInfo {
                name: "alice@example.com::dm-stale".to_owned(),
                sid: Some(RoomSid::try_new("RM_old").expect("room sid")),
            },
            participant: ParticipantInfo {
                identity: "bob@example.com/phone".to_owned(),
                sid: Some(ParticipantSid::try_new("PA_old").expect("participant sid")),
                state: None,
                attributes: waddle_sfu::ParticipantAttributes::default(),
            },
        };
        let observed_sids = observed_sids_for_participant(&env);

        assert_eq!(
            register_participant_from_join(state.as_ref(), &env, &observed_sids),
            SidObservationDisposition::StaleSid
        );
        assert!(
            recorder.registered_with_sids_snapshot().is_empty(),
            "a stale join must not recreate registry membership"
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.teardown.stale_dropped", &[]),
            Some(1)
        );
    }

    async fn assert_real_provider_departure_clears_reloaded_media(event: &str, tagged: bool) {
        let state = create_test_websocket_state_with_calls().await;
        let session = create_test_server_owner_session(state.as_ref(), "alice").await;
        let room_jid: BareJid = "reloaded-provider-leave@muc.example.com"
            .parse()
            .expect("room JID");
        let alice: FullJid = "alice@example.com/web".parse().expect("full JID");
        let call = CallId::try_new(room_jid.to_string()).expect("call");
        let identity = Identity::from_jid(alice.clone());
        let media_generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let xmpp_generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let sfu = state.deps.protocol.sfu.as_ref().expect("real SFU");
        let mut cached_media = ObservedCallSids::new(
            Some(RoomSid::try_new("RM_reloaded").expect("room SID")),
            Some(ParticipantSid::try_new("PA_reloaded").expect("participant SID")),
        );
        cached_media.media_generation = tagged.then_some(media_generation);
        assert_eq!(
            sfu.register_call_participant_observed(&call, &identity, &cached_media),
            SidObservationDisposition::Applied
        );
        assert_eq!(
            sfu.participant_occupant_session(&call, &identity),
            None,
            "provider cache restoration does not invent a logical seat"
        );
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: xmpp_generation,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        get_room_actor(state.as_ref(), &room_jid)
            .await
            .expect("room actor")
            .ask(UpsertMujiPresence {
                sender_jid: alice.clone(),
                occupant: None,
                muji: active_muji(),
            })
            .await
            .expect("Muji update")
            .expect("occupant update");
        let mut delivery = json!({
            "event": event, "id": "EV_real_reloaded_departure",
            "room": { "name": room_jid.as_str(), "sid": "RM_reloaded" }
        });
        if event == "participant_left" {
            let attributes = if tagged {
                json!({ "waddle.occupancy_generation": media_generation.to_string() })
            } else {
                json!({})
            };
            delivery["participant"] = json!({ "identity": alice.as_str(), "sid": "PA_reloaded", "attributes": attributes });
        }
        let body = serde_json::to_vec(&delivery).expect("webhook body");
        let secret = sfu
            .webhook_secret_for_room(None)
            .expect("fixture webhook secret")
            .as_bytes()
            .to_vec();
        let response = livekit_webhook_handler(
            Extension(state.clone()),
            signed_webhook_headers(&secret, &body),
            Bytes::from(body),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let room = snapshot_room(state.as_ref(), &room_jid).await.room;
        assert_eq!(room.session_generation(&alice), Some(xmpp_generation));
        assert!(room.muji_for_session("alice", &alice).is_none(), "a genuine ordinary provider departure must clear media presence despite a reloaded XMPP generation");
        assert!(!sfu.has_call_participant(&call, &identity));
        assert_eq!(
            state
                .deps
                .protocol
                .call_teardown_outbox
                .queue_stats()
                .await
                .expect("stats")
                .queued_count,
            0,
            "ordinary departures do not create takeover retirement"
        );
    }

    #[tokio::test]
    async fn tagged_cached_media_leave_clears_a_reloaded_xmpp_generations_muji_presence() {
        assert_real_provider_departure_clears_reloaded_media("participant_left", true).await;
    }

    #[tokio::test]
    async fn untagged_legacy_genuine_leave_still_clears_muji_presence() {
        assert_real_provider_departure_clears_reloaded_media("participant_left", false).await;
    }

    #[tokio::test]
    async fn untagged_legacy_room_finished_still_clears_its_media_survivor() {
        assert_real_provider_departure_clears_reloaded_media("room_finished", false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn old_room_finished_after_takeover_preserves_the_connecting_successor_and_completes_delivery(
    ) {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state_with_calls().await;
        let session = create_test_server_owner_session(state.as_ref(), "alice").await;
        let room_jid: BareJid = "takeover-room-finished@muc.example.com"
            .parse()
            .expect("room JID");
        let alice: FullJid = "alice@example.com/web".parse().expect("JID");
        let call = CallId::try_new(room_jid.to_string()).expect("call");
        let identity = Identity::from_jid(alice.clone());
        let old_generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let successor = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let sfu = state.deps.protocol.sfu.as_ref().expect("real SFU");
        let publish = |generation, name: &str| {
            sfu.issue_join_token_with_session(
                &waddle_sfu::MintGrant::unchecked(&call, &identity),
                MediaCapabilities::direct_call_peer(),
                waddle_sfu::SessionPublication {
                    session: &waddle_sfu::SessionBinding::try_new(name).expect("session"),
                    occupant: generation,
                    expected: sfu
                        .participant_registration_expectation(&call, &identity)
                        .expect("publication expectation"),
                },
            )
            .expect("mint")
            .expect("publish")
        };
        let old_token = publish(old_generation, "old-session");
        let room_sid = RoomSid::try_new("RM_old_room").expect("room SID");
        let mut connected_old_media = ObservedCallSids::new(
            Some(room_sid.clone()),
            Some(ParticipantSid::try_new("PA_old_connected").expect("SID")),
        );
        connected_old_media.media_generation = Some(old_generation);
        assert_eq!(
            sfu.register_call_participant_observed(&call, &identity, &connected_old_media),
            SidObservationDisposition::Applied
        );
        let successor_token = publish(successor, "successor-session");
        assert!(
            sfu.is_revoked(&old_token.jti),
            "the setup must complete an actual authorized takeover"
        );
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: successor,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        get_room_actor(state.as_ref(), &room_jid)
            .await
            .expect("room actor")
            .ask(UpsertMujiPresence {
                sender_jid: alice.clone(),
                occupant: None,
                muji: active_muji(),
            })
            .await
            .expect("Muji update")
            .expect("occupant update");
        // Removing g1 can finish the provider room before g2 first connects.
        // The room-only event has g1's retained room SID but no g2 media SID.
        let event_id = WebhookEventId::try_new("EV_old_takeover_room_finished").expect("event ID");
        let body = serde_json::to_vec(&json!({
            "event": "room_finished", "id": event_id.as_str(),
            "room": { "name": room_jid.as_str(), "sid": room_sid.as_str() }
        }))
        .expect("body");
        let secret = sfu
            .webhook_secret_for_room(None)
            .expect("fixture webhook secret")
            .as_bytes()
            .to_vec();
        let response = livekit_webhook_handler(
            Extension(state.clone()),
            signed_webhook_headers(&secret, &body),
            Bytes::from(body),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            default_ledger(&state)
                .observe(&event_id)
                .await
                .expect("delivery lookup"),
            WebhookDeliveryObservation::Done
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.teardown.stale_dropped", &[]),
            Some(1),
            "old room-only cleanup must be acknowledged as stale"
        );
        assert_eq!(
            sfu.participant_occupant_session(&call, &identity),
            Some(successor)
        );
        assert!(!sfu.is_revoked(&successor_token.jti));
        assert!(snapshot_room(state.as_ref(), &room_jid)
            .await
            .room
            .muji_for_session("alice", &alice)
            .is_some());

        // An already-queued old survivor sweep goes through the same fence.
        let intent_id = state
            .deps
            .protocol
            .call_teardown_outbox
            .enqueue(CallTeardownIntent {
                binding_id: None,
                call_id: call.clone(),
                target: TeardownTarget::MujiRoomSweep {
                    expected_admission_ms: None,
                    room_jid: room_jid.clone(),
                },
                generation: None,
                occupant: None,
                unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
                room_sid: Some(room_sid),
                session: None,
            })
            .await
            .expect("queued old room sweep");
        let summary = crate::call_teardown_outbox::drain_due(state.as_ref(), 8)
            .await
            .expect("drain");
        assert_eq!(summary.drained, 1);
        assert_eq!(
            state
                .deps
                .protocol
                .call_teardown_outbox
                .find(&intent_id)
                .await
                .expect("find")
                .expect("row")
                .status,
            crate::call_teardown_outbox::CallTeardownStatus::Done
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.teardown.stale_dropped", &[]),
            Some(2)
        );
        assert_eq!(
            sfu.participant_occupant_session(&call, &identity),
            Some(successor)
        );
        assert!(!sfu.is_revoked(&successor_token.jti));
        assert!(snapshot_room(state.as_ref(), &room_jid)
            .await
            .room
            .muji_for_session("alice", &alice)
            .is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tagged_displaced_webhooks_preserve_the_authorized_successors_muji_presence() {
        let state = create_test_websocket_state_with_calls().await;
        let session = create_test_server_owner_session(state.as_ref(), "alice").await;
        let room_jid: BareJid = "tagged-replacement@muc.example.com"
            .parse()
            .expect("room JID");
        let alice: FullJid = "alice@example.com/web".parse().expect("full JID");
        let call = CallId::try_new(room_jid.to_string()).expect("call");
        let identity = Identity::from_jid(alice.clone());
        let displaced = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let successor = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let sfu = state.deps.protocol.sfu.as_ref().expect("real SFU");
        let publish = |generation, name: &str| {
            sfu.issue_join_token_with_session(
                &waddle_sfu::MintGrant::unchecked(&call, &identity),
                MediaCapabilities::direct_call_peer(),
                waddle_sfu::SessionPublication {
                    session: &waddle_sfu::SessionBinding::try_new(name).expect("session"),
                    occupant: generation,
                    expected: sfu
                        .participant_registration_expectation(&call, &identity)
                        .expect("publication expectation"),
                },
            )
            .expect("mint")
            .expect("publish")
        };
        publish(displaced, "old-session");
        // The old participant's join has not arrived when the new generation
        // publishes its credentials, so its SID is not known at takeover.
        let successor_token = publish(successor, "new-session");
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: successor,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        get_room_actor(state.as_ref(), &room_jid)
            .await
            .expect("room actor")
            .ask(UpsertMujiPresence {
                sender_jid: alice.clone(),
                occupant: None,
                muji: active_muji(),
            })
            .await
            .expect("Muji update")
            .expect("occupant update");

        let secret = sfu
            .webhook_secret_for_room(None)
            .expect("fixture webhook secret")
            .as_bytes()
            .to_vec();
        for (event, id) in [
            ("participant_joined", "EV_displaced_tagged_join"),
            ("participant_left", "EV_displaced_tagged_leave"),
        ] {
            let body = serde_json::to_vec(&json!({
                "event": event,
                "id": id,
                "room": { "name": room_jid.as_str(), "sid": "RM_tagged" },
                "participant": {
                    "identity": alice.as_str(),
                    "sid": "PA_displaced",
                    "attributes": { "waddle.occupancy_generation": displaced.to_string() }
                }
            }))
            .expect("webhook body");
            let response = livekit_webhook_handler(
                Extension(state.clone()),
                signed_webhook_headers(&secret, &body),
                Bytes::from(body),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                sfu.participant_occupant_session(&call, &identity),
                Some(successor)
            );
            assert!(!sfu.is_revoked(&successor_token.jti));
            let room = snapshot_room(state.as_ref(), &room_jid).await.room;
            assert!(
                room.muji_for_session("alice", &alice).is_some(),
                "an old tagged {event} must not clear the successor's Muji advertisement"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn webhook_old_participant_sid_acknowledges_without_clear_but_current_sid_clears() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state_with_calls().await;
        let session = create_test_server_owner_session(state.as_ref(), "alice").await;
        let room_jid: BareJid = "rotating-sid@muc.example.com".parse().expect("room jid");
        let room_name = room_jid.to_string();
        let alice: FullJid = "alice@example.com/web".parse().expect("full jid");
        let call_id = CallId::try_new(room_name.clone()).expect("call id");
        let identity = Identity::from_jid(alice.clone());
        let shared_room_sid = RoomSid::try_new("RM_rotate").expect("room sid");
        let alice_occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let mut old_sids = ObservedCallSids::new(
            Some(shared_room_sid.clone()),
            Some(ParticipantSid::try_new("PA_old").expect("participant sid")),
        );
        old_sids.media_generation = Some(alice_occupancy_session);
        let mut current_sids = ObservedCallSids::new(
            Some(shared_room_sid.clone()),
            Some(ParticipantSid::try_new("PA_current").expect("participant sid")),
        );

        current_sids.media_generation = Some(alice_occupancy_session);
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: alice_occupancy_session,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        get_room_actor(state.as_ref(), &room_jid)
            .await
            .expect("room actor")
            .ask(UpsertMujiPresence {
                sender_jid: alice.clone(),
                occupant: None,
                muji: active_muji(),
            })
            .await
            .expect("muji update")
            .expect("occupant update");
        assert_eq!(
            state
                .deps
                .protocol
                .sfu
                .as_ref()
                .expect("real SFU")
                .register_call_participant_observed(&call_id, &identity, &old_sids),
            SidObservationDisposition::Applied
        );

        let secret = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("call fixture has SFU")
            .webhook_secret_for_room(None)
            .expect("call fixture SFU has a webhook secret")
            .as_bytes()
            .to_vec();
        let joined_body = serde_json::to_vec(&json!({
            "event": "participant_joined",
            "id": "EV_rotate_join",
            "room": {
                "name": room_name,
                "sid": shared_room_sid.as_str()
            },
            "participant": {
                "identity": alice.as_str(),
                "sid": current_sids
                    .participant_sid
                    .as_ref()
                    .expect("participant sid")
                    .as_str(),
                "attributes": { "waddle.occupancy_generation": alice_occupancy_session.to_string() }
            }
        }))
        .expect("serialize joined webhook body");
        let joined_response = livekit_webhook_handler(
            Extension(state.clone()),
            signed_webhook_headers(&secret, &joined_body),
            Bytes::from(joined_body),
        )
        .await
        .into_response();
        assert_eq!(joined_response.status(), StatusCode::OK);

        let stale_leave_body = serde_json::to_vec(&json!({
            "event": "participant_left",
            "id": "EV_rotate_old_leave",
            "room": {
                "name": room_jid.to_string(),
                "sid": shared_room_sid.as_str()
            },
            "participant": {
                "identity": alice.as_str(),
                "sid": old_sids
                    .participant_sid
                    .as_ref()
                    .expect("participant sid")
                    .as_str(),
                "attributes": { "waddle.occupancy_generation": alice_occupancy_session.to_string() }
            }
        }))
        .expect("serialize old leave body");
        let stale_leave_response = livekit_webhook_handler(
            Extension(state.clone()),
            signed_webhook_headers(&secret, &stale_leave_body),
            Bytes::from(stale_leave_body),
        )
        .await
        .into_response();

        assert_eq!(stale_leave_response.status(), StatusCode::OK);
        let room = snapshot_room(state.as_ref(), &room_jid).await.room;
        assert!(
            room.muji_for_session("alice", &alice).is_some(),
            "a delayed old-SID leave must acknowledge without clearing the current Muji state"
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.teardown.stale_dropped", &[]),
            Some(1)
        );

        let current_leave_body = serde_json::to_vec(&json!({
            "event": "participant_left",
            "id": "EV_rotate_current_leave",
            "room": {
                "name": room_jid.to_string(),
                "sid": shared_room_sid.as_str()
            },
            "participant": {
                "identity": alice.as_str(),
                "sid": current_sids
                    .participant_sid
                    .as_ref()
                    .expect("participant sid")
                    .as_str(),
                "attributes": { "waddle.occupancy_generation": alice_occupancy_session.to_string() }
            }
        }))
        .expect("serialize current leave body");
        let current_leave_response = livekit_webhook_handler(
            Extension(state.clone()),
            signed_webhook_headers(&secret, &current_leave_body),
            Bytes::from(current_leave_body),
        )
        .await
        .into_response();

        assert_eq!(current_leave_response.status(), StatusCode::OK);
        let room = snapshot_room(state.as_ref(), &room_jid).await.room;
        assert!(
            room.muji_for_session("alice", &alice).is_none(),
            "the current SID leave must clear the Muji advertisement"
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.teardown.stale_dropped", &[]),
            Some(1),
            "only the delayed old-SID leave should increment the stale counter"
        );
    }

    #[tokio::test]
    async fn stale_sid_drop_skips_muc_clear_and_counts_metric() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let recorder = Arc::new(RecordingSfu::default());
        recorder.set_note_disposition(TeardownDisposition::StaleSid);
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let session = create_test_server_owner_session(state.as_ref(), "alice").await;
        let room_jid: BareJid = "stale-sid@muc.example.com".parse().expect("room jid");
        let alice: FullJid = "alice@example.com/web".parse().expect("full jid");
        let alice_occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        crate::server::routes::websocket::handlers::presence::handle_muc_join(
            state.as_ref(),
            "example.com",
            &room_jid,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session: alice_occupancy_session,
                authenticated_session: Some(&session),
                registry_owner: None,
            },
        )
        .await;
        let observed_sids = ObservedCallSids {
            binding_id: None,
            media_generation: Some(alice_occupancy_session),
            observed_event_at: None,
            room_sid: Some(RoomSid::try_new("RM_stale").expect("room sid")),
            participant_sid: Some(ParticipantSid::try_new("PA_stale").expect("participant sid")),
        };
        let room_name = room_jid.to_string();

        let outcome = process_participant_left_for_identity(
            state.as_ref(),
            &room_name,
            alice.as_str(),
            Some(&observed_sids),
        )
        .await;

        assert_eq!(outcome, WebhookEffectOutcome::Stale);
        let room = snapshot_room(state.as_ref(), &room_jid).await.room;
        assert_eq!(
            room.find_nick_by_real_jid(&alice),
            Some("alice"),
            "stale SID must not clear the current occupant from the room actor"
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.teardown.stale_dropped", &[] as &[(&str, &str)]),
            Some(1)
        );
        let observed = recorder.observed_with_sids_snapshot();
        assert_eq!(
            observed.len(),
            1,
            "stale guard still inspects the webhook once"
        );
        assert_eq!(observed[0].2, observed_sids);
        assert!(
            recorder.note_with_sids_snapshot().is_empty(),
            "stale preflight must not destructively note the participant"
        );
        assert!(
            recorder.snapshot().is_empty(),
            "webhook stale drop must not trigger the admin-evict path"
        );
    }

    #[tokio::test]
    async fn participant_left_scoped_1to1_revokes_jti_and_survivor_terminate_succeeds() {
        let state = create_test_websocket_state_with_calls().await;
        let sfu = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .expect("call-enabled fixture has SFU")
            .clone();
        let alice: FullJid = "alice@example.com/web".parse().expect("alice full jid");
        let bob: FullJid = "bob@example.com/phone".parse().expect("bob full jid");
        let call_id = CallId::try_new("alice@example.com::dm-1128").expect("scoped call id");
        let alice_identity = Identity::from_jid(alice.clone());
        let bob_identity = Identity::from_jid(bob.clone());
        let bob_token = sfu
            .issue_join_token(
                &waddle_sfu::MintGrant::unchecked(&call_id, &bob_identity),
                MediaCapabilities::direct_call_peer(),
            )
            .expect("bob token");
        sfu.register_call_participant(&call_id, &alice_identity);
        sfu.register_call_participant(&call_id, &bob_identity);

        process_participant_left_for_identity(state.as_ref(), call_id.as_str(), bob.as_str(), None)
            .await;

        assert!(
            !sfu.has_call_participant(&call_id, &bob_identity),
            "participant-left must remove the crashed peer from the 1:1 call registry"
        );
        assert!(
            sfu.is_revoked(&bob_token.jti),
            "participant-left must revoke the crashed peer's issued join token"
        );
        assert!(
            sfu.has_call_participant(&call_id, &alice_identity),
            "survivor must remain registered until their own terminate"
        );

        let terminate = r#"<iq xmlns='jabber:client' id='term-1128' type='set' to='bob@example.com/phone'>
            <jingle xmlns='urn:xmpp:jingle:1' action='session-terminate' sid='dm-1128'>
                <reason><success/></reason>
            </jingle>
        </iq>"#;
        let responses = handle_iq(
            terminate,
            "example.com",
            "muc.example.com",
            state.as_ref(),
            None,
            &ConnectionPhase::ready(alice.clone(), false),
        )
        .await;

        assert_eq!(
            responses.len(),
            1,
            "survivor terminate should be acked: {responses:?}"
        );
        let reply = responses[0].as_str();
        assert!(
            reply.contains(r#"type='result'"#) && reply.contains(r#"id='term-1128'"#),
            "survivor terminate should return an empty IQ result, got: {reply}"
        );
        assert!(
            !sfu.has_call_participant(&call_id, &alice_identity),
            "survivor terminate must unregister the remaining participant"
        );
    }
}

#[cfg(test)]
#[path = "livekit_webhook_tenant_tests.rs"]
mod tenant_tests;

#[cfg(test)]
#[path = "livekit_webhook_dedicated_sfu_tests.rs"]
mod dedicated_sfu_tests;
