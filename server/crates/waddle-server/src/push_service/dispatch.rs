//! Web Push dispatch bridge for the publish-job worker.
//!
//! Owns the translations between this crate's XMPP-side state (the
//! XEP-0357 `<notification>` payload XML and sealed `push_devices`
//! rows) and the typed `waddle_xmpp::push` foundations
//! (`SubscriptionKeys`, `PushEnvelope`, `encrypt::encrypt`,
//! `VapidSigner::sign`, `WebPushSender::send`).
//!
//! Keeping it as a submodule keeps `push_service.rs` focused on
//! durable-queue mechanics; the cross-crate seam lives here so a
//! future reviewer can read the full Web Push delivery flow in one
//! file.

use std::sync::Arc;

use jid::{BareJid, Jid};
use minidom::Element;
use url::Url;
use waddle_xmpp::push::apns::ApnsCall;
use waddle_xmpp::push::envelope::{push_topic_for, NotificationClass, PushEnvelope};
use waddle_xmpp::push::names::PushNames;
use waddle_xmpp::push::types::{SubscriptionKeys, TransientFailure, VapidSub, WebPushOutcome};
use waddle_xmpp::push::vapid::{aud_for, vapid_k_header, VapidSigner};
use waddle_xmpp::push::{encrypt, WebPushRequest, WebPushSender};
use waddle_xmpp::telemetry::attributes::{PushFailureClass, PushRetryReason};
use waddle_xmpp::xep::xep0357::NS_PUSH;
use waddle_xmpp::XmppError;

use super::commands::PushDeviceEnvironment;
use super::{PushDevicePlatform, PushSecretCipher};

/// `urn:waddle:push:context:0` — the typed routing envelope the chat
/// notification publisher emits as a child of `<notification>`. Mirrors
/// the constant defined in [`crate::notification_outbox`].
const NS_WADDLE_PUSH_CONTEXT: &str = "urn:waddle:push:context:0";
/// XEP-0357 §4 data-form FORM_TYPE value.
const XEP0357_SUMMARY_FORM_TYPE: &str = "urn:xmpp:push:summary";
/// XEP-0357 §4 summary form fields.
const SUMMARY_MESSAGE_COUNT: &str = "message-count";
const SUMMARY_LAST_MESSAGE_SENDER: &str = "last-message-sender";
const SUMMARY_LAST_MESSAGE_BODY: &str = "last-message-body";
/// XEP-0004 data-forms namespace.
const NS_DATA_FORMS: &str = "jabber:x:data";

/// Retry evidence carried directly from typed provider outcomes to the durable
/// worker. Persistence status strings are diagnostics, never scheduler inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RetryMetadata {
    pub(super) failure_class: PushFailureClass,
    pub(super) reason: PushRetryReason,
}

impl RetryMetadata {
    pub(super) const PRE_SEND: Self = Self {
        failure_class: PushFailureClass::PreSend,
        reason: PushRetryReason::PreSend,
    };

    pub(super) const fn refused(reason: PushRetryReason) -> Self {
        Self {
            failure_class: PushFailureClass::ProvenRefusal,
            reason,
        }
    }

    pub(super) fn for_transport_failure(failure: &TransientFailure) -> Self {
        match failure {
            TransientFailure::Connect => Self::PRE_SEND,
            TransientFailure::Network | TransientFailure::Timeout => Self {
                failure_class: PushFailureClass::UnknownAfterSend,
                reason: PushRetryReason::UnknownAfterSend,
            },
            TransientFailure::ServerError { .. } => Self {
                failure_class: PushFailureClass::UnknownAfterSend,
                reason: PushRetryReason::ProviderServerError,
            },
        }
    }
}

pub(super) fn web_push_retry_metadata(outcome: &WebPushOutcome) -> Option<RetryMetadata> {
    match outcome {
        WebPushOutcome::Transient { kind } => Some(RetryMetadata::for_transport_failure(kind)),
        WebPushOutcome::RateLimited { .. } => {
            Some(RetryMetadata::refused(PushRetryReason::RateLimited))
        }
        WebPushOutcome::ClockSkew { .. } => Some(RetryMetadata::refused(PushRetryReason::PreSend)),
        WebPushOutcome::Delivered { .. }
        | WebPushOutcome::SubscriptionGone { .. }
        | WebPushOutcome::PayloadTooLarge { .. }
        | WebPushOutcome::BadRequest { .. } => None,
    }
}

/// Parsed XEP-0357 §4 notification payload as we emit it on the wire.
/// Protocol fields are typed at the parsing boundary so downstream
/// (encrypt + envelope + topic computation) never touches unvalidated
/// strings — per CLAUDE.md typed-payloads hard rule.
#[derive(Debug, Clone)]
pub(crate) struct ParsedPushPayload {
    /// XEP-0357 §4 `message-count` summary form field. `None` if the
    /// publisher omitted it.
    pub message_count: Option<u64>,
    /// `<context conversation='...'/>` — bare JID of the DM peer or
    /// MUC room. Parsed via `jid::BareJid::from_str` at this boundary
    /// so an invalid JID surfaces here as a typed publish-error and
    /// never reaches the envelope serializer or topic hash.
    pub conversation: BareJid,
    /// `<context thread='...'/>` — XEP-0201 thread id. The XEP
    /// defines thread as free-form text (any printable string the
    /// originating client wishes to use), so a typed newtype here
    /// would only carry "non-empty" — the same invariant the
    /// `filter(|t| !t.is_empty())` step preserves. Kept as
    /// `Option<String>` with this comment documenting the choice.
    pub thread: Option<String>,
    /// `<context class='...'/>` — typed closed-set notification
    /// class. Parsed via `NotificationClass::from_db_value`; unknown
    /// values are rejected at this boundary, not silently folded to
    /// `Mention`.
    pub class: NotificationClass,
    /// `<context seq='...'/>`: the message's position in its conversation
    /// archive, shipped as `PushEnvelope.seq`. `None` when the publisher
    /// could not resolve it.
    pub seq: Option<u64>,
    /// `<context stanza-id='...'/>` — the originating message's
    /// XEP-0359 stanza-id (#779). Sourced into `PushEnvelope.item`
    /// so the service worker's in-band-vs-Web-Push dedupe key matches
    /// what the foreground tab posts. `None` when the publisher
    /// omitted it (the envelope falls back to the pubsub item id).
    pub stanza_id: Option<ContextStanzaId>,
    /// Validated call metadata; required for call notifications only.
    pub call: Option<ApnsCall>,
    /// Who wrote the last message and what, when the publisher put them
    /// in the summary form. The user server does so only for a
    /// conversation whose owner opted in (`urn:waddle:push:rich:0`).
    pub content: Option<SummaryContent>,
}

/// XEP-0357 §4 sender and body, with optional Waddle display names.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SummaryContent {
    pub sender: Jid,
    pub body: Option<String>,
    pub names: PushNames,
}

/// Message content stays out of logs.
impl std::fmt::Debug for SummaryContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SummaryContent")
            .field("has_body", &self.body.is_some())
            .finish_non_exhaustive()
    }
}

/// Non-empty XEP-0359 stanza-id lifted off the typed context at the
/// parse boundary (#779). Downstream it is an opaque equality token —
/// the SW only ever compares it against the id the foreground tab
/// posted — so the newtype's invariant is exactly "non-empty",
/// enforced by the only constructor. (The full
/// `waddle_xmpp_core::xep0359::StanzaId` pairs the id with its `by`
/// archive JID; the context attribute deliberately carries only the
/// id, since the SW dedup key is unscoped.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContextStanzaId(String);

impl ContextStanzaId {
    fn parse(value: &str) -> Option<Self> {
        if value.is_empty() {
            None
        } else {
            Some(Self(value.to_owned()))
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The dedup key shipped as `PushEnvelope.item` (#779): the
/// originating message's XEP-0359 stanza-id when the context carries
/// it, else the pubsub item id (the outbox job id) — the pre-#779
/// behavior, kept as the fallback so a payload without the typed
/// attribute still produces a usable (if non-matching) key.
pub(crate) fn envelope_item<'a>(parsed: &'a ParsedPushPayload, pubsub_item_id: &'a str) -> &'a str {
    parsed
        .stanza_id
        .as_ref()
        .map(ContextStanzaId::as_str)
        .unwrap_or(pubsub_item_id)
}

/// Parse the serialized `<notification>` element. Strictly validates
/// the outer name+namespace (the XEP-0357 §4 envelope) and then
/// parses the typed `<context>` attributes into typed Rust values:
///
/// - `conversation` → `BareJid`
/// - `class` → `NotificationClass`
/// - `thread` → free-form XEP-0201 id (non-empty `String`)
/// - summary form `message-count` → `u64`
pub(crate) fn parse_publish_payload(payload_xml: &str) -> Result<ParsedPushPayload, XmppError> {
    let payload: Element = payload_xml.parse().map_err(|err: minidom::Error| {
        XmppError::internal(format!("XEP-0357 payload is not valid XML: {err}"))
    })?;
    if !payload.is("notification", NS_PUSH) {
        return Err(XmppError::internal(
            "XEP-0357 payload is not <notification xmlns='urn:xmpp:push:0'>".to_string(),
        ));
    }
    let context = payload
        .children()
        .find(|child| child.is("context", NS_WADDLE_PUSH_CONTEXT))
        .ok_or_else(|| {
            XmppError::internal(
                "XEP-0357 payload missing <context xmlns='urn:waddle:push:context:0'/>".to_string(),
            )
        })?;
    let conversation_str = context.attr("conversation").ok_or_else(|| {
        XmppError::internal("waddle <context> missing conversation attribute".to_string())
    })?;
    let conversation: BareJid = conversation_str.parse().map_err(|err| {
        XmppError::internal(format!(
            "waddle <context> conversation is not a valid bare JID ({conversation_str:?}): {err}"
        ))
    })?;
    let class_str = context.attr("class").ok_or_else(|| {
        XmppError::internal("waddle <context> missing class attribute".to_string())
    })?;
    let class = NotificationClass::from_db_value(class_str).map_err(|err| {
        XmppError::internal(format!("waddle <context> class is not recognized: {err}"))
    })?;
    let thread = context
        .attr("thread")
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let stanza_id = context.attr("stanza-id").and_then(ContextStanzaId::parse);
    let call = if class == NotificationClass::Call {
        let call = context
            .get_child("call", NS_WADDLE_PUSH_CONTEXT)
            .ok_or_else(|| XmppError::internal("call context missing call metadata"))?;
        let sid = call
            .attr("sid")
            .filter(|sid| !sid.is_empty())
            .ok_or_else(|| XmppError::internal("call metadata missing session id"))?;
        let video = match call.attr("video") {
            Some("true") => true,
            Some("false") => false,
            _ => return Err(XmppError::internal("call metadata has invalid video flag")),
        };
        let expires = call
            .attr("expires")
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| XmppError::internal("call metadata has invalid expiry"))?;
        Some(ApnsCall {
            sid: xmpp_parsers::jingle::SessionId(sid.to_owned()),
            video,
            expires,
        })
    } else {
        None
    };
    let summary = parse_summary(&payload, class);
    Ok(ParsedPushPayload {
        message_count: summary.message_count,
        content: summary.content,
        conversation,
        thread,
        class,
        seq: context.attr("seq").and_then(|seq| seq.parse().ok()),
        stanza_id,
        call,
    })
}

/// Preserve provider-less minimal fixtures without accepting malformed call metadata.
pub(super) fn has_call_context(payload_xml: &str) -> bool {
    payload_xml.parse::<Element>().ok().is_some_and(|payload| {
        payload.children().any(|child| {
            child.is("context", NS_WADDLE_PUSH_CONTEXT)
                && child.attr("class") == Some(NotificationClass::Call.as_db_value())
        })
    })
}

#[derive(Default)]
struct Summary {
    message_count: Option<u64>,
    content: Option<SummaryContent>,
}

/// Reads the XEP-0357 §4 summary form. Fields of a form with another
/// `FORM_TYPE` are not trusted. The optional content never fails the
/// publish: a sender that is not a JID leaves the notification minimal.
fn parse_summary(notification: &Element, class: NotificationClass) -> Summary {
    let Some(form) = notification
        .children()
        .find(|child| child.is("x", NS_DATA_FORMS))
    else {
        return Summary::default();
    };
    let value_of = |var: &str| {
        form.children()
            .filter(|field| field.is("field", NS_DATA_FORMS))
            .find(|field| field.attr("var") == Some(var))
            .and_then(|field| field.get_child("value", NS_DATA_FORMS))
            .map(Element::text)
    };
    if value_of("FORM_TYPE").as_deref() != Some(XEP0357_SUMMARY_FORM_TYPE) {
        return Summary::default();
    }
    Summary {
        message_count: value_of(SUMMARY_MESSAGE_COUNT).and_then(|count| count.parse().ok()),
        content: value_of(SUMMARY_LAST_MESSAGE_SENDER)
            .and_then(|sender| sender.parse::<Jid>().ok())
            .map(|sender| SummaryContent {
                sender,
                body: value_of(SUMMARY_LAST_MESSAGE_BODY).filter(|body| !body.is_empty()),
                names: PushNames::parse(notification, class),
            }),
    }
}

/// A `push_devices` row with its sealed provider material — exactly
/// what the worker needs to materialize a typed Web Push subscription
/// outside the DB transaction.
#[derive(Debug, Clone)]
pub(crate) struct SealedActiveDevice {
    pub device_id: String,
    pub platform: PushDevicePlatform,
    /// `push_devices.environment` parsed at the load boundary. `None`
    /// when the stored value is neither `prod` nor `sandbox` (only
    /// possible for rows not written by the XEP-0050 `register-device`
    /// command, which requires one of the two).
    pub environment: Option<PushDeviceEnvironment>,
    pub sealed_endpoint: Option<String>,
    /// `push_devices.provider_token`: the Web Push `auth` secret, the
    /// APNs device token or the FCM registration token, sealed.
    pub sealed_provider_token: Option<String>,
    /// `push_devices.provider_key_material`: the Web Push or FCM
    /// `p256dh` key, sealed.
    pub sealed_key_material: Option<String>,
    /// `push_devices.provider_auth`: the FCM `auth` secret, sealed.
    pub sealed_provider_auth: Option<String>,
}

/// Resolved Web Push target ready for `encrypt` + `send`.
pub(crate) struct WebPushTarget {
    pub endpoint: Url,
    pub keys: SubscriptionKeys,
}

/// Reason a device row was not converted into a [`WebPushTarget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeviceSkipReason {
    /// Missing sealed material (endpoint, p256dh, or auth).
    MissingProviderMaterial,
    /// Unseal failed (root key drift or tampering).
    UnsealFailed,
    /// Endpoint URL did not parse as `https://...`.
    InvalidEndpoint,
    /// `p256dh` / `auth_secret` did not decode/validate.
    InvalidSubscriptionKeys,
}

impl WebPushTarget {
    /// Unseal a Web Push `push_devices` row into a typed
    /// `WebPushTarget`. The worker only calls this for
    /// [`PushDevicePlatform::Web`] rows. Returns `Err(reason)` for rows
    /// that are non-deliverable (missing or malformed material), so the
    /// worker can record a clear typed attempt status without bubbling
    /// the row up as a hard error.
    pub fn try_from_sealed(
        device: &SealedActiveDevice,
        cipher: &PushSecretCipher,
    ) -> Result<WebPushTarget, DeviceSkipReason> {
        let (Some(ep_sealed), Some(auth_sealed), Some(p256dh_sealed)) = (
            device.sealed_endpoint.as_ref(),
            device.sealed_provider_token.as_ref(),
            device.sealed_key_material.as_ref(),
        ) else {
            return Err(DeviceSkipReason::MissingProviderMaterial);
        };
        let ep_plain = cipher
            .open(ep_sealed)
            .map_err(|_| DeviceSkipReason::UnsealFailed)?;
        let auth_plain = cipher
            .open(auth_sealed)
            .map_err(|_| DeviceSkipReason::UnsealFailed)?;
        let p256dh_plain = cipher
            .open(p256dh_sealed)
            .map_err(|_| DeviceSkipReason::UnsealFailed)?;
        let endpoint = Url::parse(&ep_plain).map_err(|_| DeviceSkipReason::InvalidEndpoint)?;
        if endpoint.scheme() != "https" {
            return Err(DeviceSkipReason::InvalidEndpoint);
        }
        let keys = SubscriptionKeys::from_base64url(&p256dh_plain, &auth_plain)
            .map_err(|_| DeviceSkipReason::InvalidSubscriptionKeys)?;
        Ok(WebPushTarget { endpoint, keys })
    }
}

/// Encrypt + sign + send one Web Push message and return its typed
/// outcome. Errors only on internal bugs (encrypt/sign failure, aud
/// derivation failure); transport-layer failures land in
/// [`WebPushOutcome`] variants.
pub(crate) async fn dispatch_one_web_push(
    target: &WebPushTarget,
    parsed: &ParsedPushPayload,
    item_id: &str,
    recipient: &str,
    signer: &Arc<dyn VapidSigner>,
    sub: &VapidSub,
    sender: &Arc<dyn WebPushSender>,
) -> Result<WebPushOutcome, XmppError> {
    let push_class = parsed.class.transport_policy();
    // Render the typed `BareJid` / `NotificationClass` to the wire
    // shapes the SW envelope expects exactly once here, at the seam.
    let conversation_str = parsed.conversation.to_string();
    let envelope = PushEnvelope::new(
        parsed.class.as_db_value(),
        &conversation_str,
        parsed.thread.as_deref(),
        envelope_item(parsed, item_id),
        parsed.message_count,
        recipient,
    )
    .with_seq(parsed.seq);
    let plaintext = envelope.to_plaintext();
    let payload = encrypt::encrypt(&target.keys, &plaintext, push_class.bucket_size())
        .map_err(|err| XmppError::internal(format!("web push encrypt failed: {err}")))?;
    let aud = aud_for(&target.endpoint)
        .map_err(|err| XmppError::internal(format!("web push aud derive failed: {err}")))?;
    let jwt = signer
        .sign(&aud, sub)
        .map_err(|err| XmppError::internal(format!("web push JWT sign failed: {err}")))?;
    let public_key = signer.current_public_key();
    let key_b64u = vapid_k_header(&public_key);
    let topic = push_topic_for(push_class, recipient, &conversation_str);
    let outcome = sender
        .send(WebPushRequest {
            endpoint: &target.endpoint,
            payload: &payload,
            vapid_jwt: &jwt,
            vapid_public_key_b64u: &key_b64u,
            topic: Some(&topic),
            ttl: push_class.ttl(),
            urgency: push_class.urgency(),
        })
        .await;
    Ok(outcome)
}

/// Map a typed [`WebPushOutcome`] to the string value persisted in
/// `push_delivery_attempts.status`. Kept in one place so the worker
/// and the future XEP-0357 §6 cleanup chain agree on the wire format.
pub(crate) fn outcome_to_attempt_status(outcome: &WebPushOutcome) -> &'static str {
    match outcome {
        WebPushOutcome::Delivered { .. } => ATTEMPT_STATUS_WEB_DELIVERED,
        WebPushOutcome::SubscriptionGone { .. } => ATTEMPT_STATUS_WEB_GONE,
        WebPushOutcome::ClockSkew { .. } => ATTEMPT_STATUS_WEB_CLOCK_SKEW,
        WebPushOutcome::RateLimited { .. } => ATTEMPT_STATUS_WEB_RATE_LIMITED,
        WebPushOutcome::PayloadTooLarge { .. } => ATTEMPT_STATUS_WEB_PAYLOAD_TOO_LARGE,
        WebPushOutcome::BadRequest { .. } => ATTEMPT_STATUS_WEB_BAD_REQUEST,
        WebPushOutcome::Transient {
            kind: TransientFailure::Connect,
        } => ATTEMPT_STATUS_WEB_CONNECT_FAILED,
        WebPushOutcome::Transient {
            kind: TransientFailure::ServerError { .. },
        } => ATTEMPT_STATUS_WEB_SERVER_ERROR,
        WebPushOutcome::Transient {
            kind: TransientFailure::Network | TransientFailure::Timeout,
        } => ATTEMPT_STATUS_WEB_TRANSIENT,
    }
}

/// Status string written when a device row was non-deliverable
/// (missing material, etc.) so an operator can see why.
pub(crate) fn skip_reason_to_attempt_status(reason: DeviceSkipReason) -> &'static str {
    match reason {
        DeviceSkipReason::MissingProviderMaterial => ATTEMPT_STATUS_WEB_MISSING_MATERIAL,
        DeviceSkipReason::UnsealFailed => ATTEMPT_STATUS_WEB_UNSEAL_FAILED,
        DeviceSkipReason::InvalidEndpoint => ATTEMPT_STATUS_WEB_INVALID_ENDPOINT,
        DeviceSkipReason::InvalidSubscriptionKeys => ATTEMPT_STATUS_WEB_INVALID_KEYS,
    }
}

// Typed attempt-status constants. Kept here next to the
// outcome-to-status mapper so the wire format and the typed
// `WebPushOutcome` enum stay in lockstep.
pub(crate) const ATTEMPT_STATUS_WEB_DELIVERED: &str = "web-delivered";
pub(crate) const ATTEMPT_STATUS_WEB_GONE: &str = "web-gone";
pub(crate) const ATTEMPT_STATUS_WEB_CLOCK_SKEW: &str = "web-clock-skew";
pub(crate) const ATTEMPT_STATUS_WEB_RATE_LIMITED: &str = "web-rate-limited";
pub(crate) const ATTEMPT_STATUS_WEB_PAYLOAD_TOO_LARGE: &str = "web-payload-too-large";
pub(crate) const ATTEMPT_STATUS_WEB_BAD_REQUEST: &str = "web-bad-request";
pub(crate) const ATTEMPT_STATUS_WEB_CONNECT_FAILED: &str = "web-connect-failed";
pub(crate) const ATTEMPT_STATUS_WEB_SERVER_ERROR: &str = "web-server-error";
pub(crate) const ATTEMPT_STATUS_WEB_TRANSIENT: &str = "web-transient";
pub(crate) const ATTEMPT_STATUS_WEB_MISSING_MATERIAL: &str = "web-missing-material";
pub(crate) const ATTEMPT_STATUS_WEB_UNSEAL_FAILED: &str = "web-unseal-failed";
pub(crate) const ATTEMPT_STATUS_WEB_INVALID_ENDPOINT: &str = "web-invalid-endpoint";
pub(crate) const ATTEMPT_STATUS_WEB_INVALID_KEYS: &str = "web-invalid-keys";

#[cfg(test)]
mod tests {
    use super::*;
    use waddle_xmpp::push::envelope::{push_class_for_db_value, PushClass};

    #[test]
    fn typed_web_push_outcomes_carry_retry_evidence() {
        for (outcome, class, reason) in [
            (
                WebPushOutcome::Transient {
                    kind: TransientFailure::Connect,
                },
                PushFailureClass::PreSend,
                PushRetryReason::PreSend,
            ),
            (
                WebPushOutcome::Transient {
                    kind: TransientFailure::Network,
                },
                PushFailureClass::UnknownAfterSend,
                PushRetryReason::UnknownAfterSend,
            ),
            (
                WebPushOutcome::Transient {
                    kind: TransientFailure::Timeout,
                },
                PushFailureClass::UnknownAfterSend,
                PushRetryReason::UnknownAfterSend,
            ),
            (
                WebPushOutcome::Transient {
                    kind: TransientFailure::ServerError { status: 503 },
                },
                PushFailureClass::UnknownAfterSend,
                PushRetryReason::ProviderServerError,
            ),
            (
                WebPushOutcome::RateLimited {
                    status: 429,
                    retry_after: None,
                },
                PushFailureClass::ProvenRefusal,
                PushRetryReason::RateLimited,
            ),
            (
                WebPushOutcome::ClockSkew { status: 401 },
                PushFailureClass::ProvenRefusal,
                PushRetryReason::PreSend,
            ),
        ] {
            assert_eq!(
                web_push_retry_metadata(&outcome),
                Some(RetryMetadata {
                    failure_class: class,
                    reason
                })
            );
        }
        for outcome in [
            WebPushOutcome::Delivered { status: 201 },
            WebPushOutcome::SubscriptionGone { status: 410 },
            WebPushOutcome::PayloadTooLarge { status: 413 },
            WebPushOutcome::BadRequest { status: 0 },
            WebPushOutcome::BadRequest { status: 400 },
        ] {
            assert_eq!(web_push_retry_metadata(&outcome), None);
        }
        assert_eq!(
            outcome_to_attempt_status(&WebPushOutcome::Transient {
                kind: TransientFailure::Connect
            }),
            ATTEMPT_STATUS_WEB_CONNECT_FAILED
        );
    }

    #[test]
    fn server_response_is_persisted_separately_from_lost_response() {
        use waddle_xmpp::push::types::TransientFailure;
        assert_eq!(
            outcome_to_attempt_status(&WebPushOutcome::Transient {
                kind: TransientFailure::ServerError { status: 503 }
            }),
            ATTEMPT_STATUS_WEB_SERVER_ERROR
        );
        for kind in [TransientFailure::Network, TransientFailure::Timeout] {
            assert_eq!(
                outcome_to_attempt_status(&WebPushOutcome::Transient { kind }),
                ATTEMPT_STATUS_WEB_TRANSIENT
            );
        }
    }

    /// Build a notification XML payload via structured `minidom`
    /// builders (per CLAUDE.md "XML generation hard rule": never via
    /// `format!`/`push_str` — even in tests, because string-built XML
    /// trivially escapes special characters incorrectly and gives the
    /// parser the wrong byte sequence for any non-ASCII input).
    fn build_notification_xml(
        class: &str,
        conversation: &str,
        thread: Option<&str>,
        message_count: Option<u64>,
    ) -> String {
        let summary = build_summary_form(message_count);
        let context = build_context_element(class, conversation, thread);
        let notification = Element::builder("notification", NS_PUSH)
            .append(summary)
            .append(context)
            .build();
        String::from(&notification)
    }

    fn build_summary_form(message_count: Option<u64>) -> Element {
        // XEP-0357 §4 example shows `<x xmlns='jabber:x:data'>` with
        // no `type` attribute; production `build_xep0357_summary_form`
        // dropped `type='result'` in an earlier review pass and this
        // test fixture must match the on-wire shape.
        let mut form = Element::builder("x", NS_DATA_FORMS).append(
            Element::builder("field", NS_DATA_FORMS)
                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "FORM_TYPE")
                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
                .append(
                    Element::builder("value", NS_DATA_FORMS)
                        .append(XEP0357_SUMMARY_FORM_TYPE)
                        .build(),
                )
                .build(),
        );
        if let Some(count) = message_count {
            form = form.append(
                Element::builder("field", NS_DATA_FORMS)
                    .attr(
                        minidom::rxml::xml_ncname!("var").to_owned(),
                        "message-count",
                    )
                    .append(
                        Element::builder("value", NS_DATA_FORMS)
                            .append(count.to_string())
                            .build(),
                    )
                    .build(),
            );
        }
        form.build()
    }

    fn build_context_element(class: &str, conversation: &str, thread: Option<&str>) -> Element {
        let mut ctx = Element::builder("context", NS_WADDLE_PUSH_CONTEXT)
            .attr(
                minidom::rxml::xml_ncname!("conversation").to_owned(),
                conversation,
            )
            .attr(minidom::rxml::xml_ncname!("class").to_owned(), class);
        if let Some(t) = thread {
            ctx = ctx.attr(minidom::rxml::xml_ncname!("thread").to_owned(), t);
        }
        ctx.build()
    }

    /// Fixture with the #779 typed `stanza-id` context attribute.
    fn build_notification_xml_with_stanza_id(stanza_id: &str) -> String {
        let summary = build_summary_form(Some(1));
        let context = Element::builder("context", NS_WADDLE_PUSH_CONTEXT)
            .attr(
                minidom::rxml::xml_ncname!("conversation").to_owned(),
                "alice@example.com",
            )
            .attr(minidom::rxml::xml_ncname!("class").to_owned(), "dm")
            .attr(
                minidom::rxml::xml_ncname!("stanza-id").to_owned(),
                stanza_id,
            )
            .build();
        let notification = Element::builder("notification", NS_PUSH)
            .append(summary)
            .append(context)
            .build();
        String::from(&notification)
    }

    // #779: the XEP-0359 stanza-id rides the typed context attribute
    // and becomes the SW dedup key; the pubsub item id (job id) stays
    // the fallback when absent.
    #[test]
    fn parse_publish_payload_extracts_stanza_id() {
        let xml = build_notification_xml_with_stanza_id("stanza-abc-123");
        let parsed = parse_publish_payload(&xml).expect("valid payload");
        assert_eq!(
            parsed.stanza_id.as_ref().map(ContextStanzaId::as_str),
            Some("stanza-abc-123")
        );
        assert_eq!(envelope_item(&parsed, "job-uuid"), "stanza-abc-123");
    }

    #[test]
    fn parse_publish_payload_missing_stanza_id_falls_back_to_item_id() {
        let xml = build_notification_xml("dm", "alice@example.com", None, Some(1));
        let parsed = parse_publish_payload(&xml).expect("valid payload");
        assert!(parsed.stanza_id.is_none());
        assert_eq!(envelope_item(&parsed, "job-uuid"), "job-uuid");
    }

    #[test]
    fn parse_publish_payload_extracts_all_fields() {
        let xml = build_notification_xml(
            "personal_mention",
            "room@conf.example.com",
            Some("thread-1"),
            Some(7),
        );
        let parsed = parse_publish_payload(&xml).expect("valid payload");
        assert_eq!(parsed.class, NotificationClass::PersonalMention);
        assert_eq!(parsed.conversation.to_string(), "room@conf.example.com");
        assert_eq!(parsed.thread.as_deref(), Some("thread-1"));
        assert_eq!(parsed.message_count, Some(7));
    }

    #[test]
    fn parse_publish_payload_treats_missing_thread_as_none() {
        let xml = build_notification_xml("dm", "alice@example.com", None, Some(1));
        let parsed = parse_publish_payload(&xml).expect("valid payload");
        assert!(parsed.thread.is_none());
    }

    #[test]
    fn parse_publish_payload_rejects_wrong_root() {
        let wrong = Element::builder("message", "jabber:client").build();
        let xml = String::from(&wrong);
        let err = parse_publish_payload(&xml).unwrap_err();
        assert!(err.to_string().contains("not <notification"));
    }

    #[test]
    fn parse_publish_payload_requires_context() {
        let bare = Element::builder("notification", NS_PUSH).build();
        let xml = String::from(&bare);
        let err = parse_publish_payload(&xml).unwrap_err();
        assert!(err.to_string().contains("missing <context"));
    }

    #[test]
    fn parse_publish_payload_rejects_invalid_conversation_jid() {
        // Typed-payloads invariant: an unparseable JID must be rejected
        // at the boundary, not silently propagated as raw String into
        // the envelope or the topic hash.
        let xml = build_notification_xml("dm", "not a jid", None, Some(1));
        let err = parse_publish_payload(&xml).unwrap_err();
        assert!(
            err.to_string().contains("not a valid bare JID"),
            "expected typed JID parse error, got: {err}"
        );
    }

    #[test]
    fn parse_publish_payload_rejects_unknown_class() {
        // Closed-set invariant: classes outside `NotificationClass`
        // must be rejected at the boundary so the envelope and topic
        // computation never receive an unrecognized value.
        let xml = build_notification_xml("totally-bogus-class", "alice@example.com", None, None);
        let err = parse_publish_payload(&xml).unwrap_err();
        assert!(
            err.to_string().contains("class is not recognized"),
            "expected typed class parse error, got: {err}"
        );
    }

    #[test]
    fn parse_publish_payload_ignores_non_summary_form() {
        // Form is present but FORM_TYPE doesn't match XEP-0357 §4.
        // message-count must be ignored — we don't trust counters
        // from unknown forms.
        // Match the production summary form shape (no `type` attr).
        let wrong_form = Element::builder("x", NS_DATA_FORMS)
            .append(
                Element::builder("field", NS_DATA_FORMS)
                    .attr(minidom::rxml::xml_ncname!("var").to_owned(), "FORM_TYPE")
                    .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
                    .append(
                        Element::builder("value", NS_DATA_FORMS)
                            .append("some:other:form")
                            .build(),
                    )
                    .build(),
            )
            .append(
                Element::builder("field", NS_DATA_FORMS)
                    .attr(
                        minidom::rxml::xml_ncname!("var").to_owned(),
                        "message-count",
                    )
                    .append(
                        Element::builder("value", NS_DATA_FORMS)
                            .append("42")
                            .build(),
                    )
                    .build(),
            )
            .build();
        let notification = Element::builder("notification", NS_PUSH)
            .append(wrong_form)
            .append(build_context_element("dm", "alice@example.com", None))
            .build();
        let xml = String::from(&notification);
        let parsed = parse_publish_payload(&xml).expect("payload parses");
        assert_eq!(parsed.message_count, None);
    }

    fn summary_field(var: &str, value: &str) -> Element {
        Element::builder("field", NS_DATA_FORMS)
            .attr(minidom::rxml::xml_ncname!("var").to_owned(), var)
            .append(
                Element::builder("value", NS_DATA_FORMS)
                    .append(value)
                    .build(),
            )
            .build()
    }

    fn notification_xml_with_form(form_type: &str, sender: &str, body: Option<&str>) -> String {
        let mut form = Element::builder("x", NS_DATA_FORMS)
            .append(summary_field("FORM_TYPE", form_type))
            .append(summary_field(SUMMARY_LAST_MESSAGE_SENDER, sender));
        if let Some(body) = body {
            form = form.append(summary_field(SUMMARY_LAST_MESSAGE_BODY, body));
        }
        let notification = Element::builder("notification", NS_PUSH)
            .append(form.build())
            .append(build_context_element("dm", "alice@example.com", None))
            .build();
        String::from(&notification)
    }

    #[test]
    fn parse_publish_payload_reads_the_summary_sender_and_body() {
        let xml = notification_xml_with_form(
            XEP0357_SUMMARY_FORM_TYPE,
            "alice@example.com/phone",
            Some("see you at 5"),
        );
        let content = parse_publish_payload(&xml)
            .expect("payload parses")
            .content
            .expect("content");
        assert_eq!(content.sender.to_string(), "alice@example.com/phone");
        assert_eq!(content.body.as_deref(), Some("see you at 5"));
        assert!(!format!("{content:?}").contains("see you"));
    }

    #[test]
    fn parse_publish_payload_keeps_a_sender_whose_body_was_withheld() {
        let xml =
            notification_xml_with_form(XEP0357_SUMMARY_FORM_TYPE, "alice@example.com/phone", None);
        let content = parse_publish_payload(&xml)
            .expect("payload parses")
            .content
            .expect("content");
        assert_eq!(content.body, None);
    }

    #[test]
    fn parse_publish_payload_ignores_content_it_cannot_trust() {
        for xml in [
            notification_xml_with_form("some:other:form", "alice@example.com/phone", Some("hi")),
            notification_xml_with_form(XEP0357_SUMMARY_FORM_TYPE, "not a jid@", Some("hi")),
        ] {
            let parsed = parse_publish_payload(&xml).expect("payload parses");
            assert!(parsed.content.is_none());
        }
    }

    #[test]
    fn outcome_to_attempt_status_covers_every_variant() {
        // Exhaustive — if a future variant lands the match in
        // `outcome_to_attempt_status` will not compile.
        for (outcome, expected) in [
            (
                WebPushOutcome::Delivered { status: 201 },
                ATTEMPT_STATUS_WEB_DELIVERED,
            ),
            (
                WebPushOutcome::SubscriptionGone { status: 410 },
                ATTEMPT_STATUS_WEB_GONE,
            ),
            (
                WebPushOutcome::ClockSkew { status: 401 },
                ATTEMPT_STATUS_WEB_CLOCK_SKEW,
            ),
            (
                WebPushOutcome::RateLimited {
                    status: 429,
                    retry_after: None,
                },
                ATTEMPT_STATUS_WEB_RATE_LIMITED,
            ),
            (
                WebPushOutcome::PayloadTooLarge { status: 413 },
                ATTEMPT_STATUS_WEB_PAYLOAD_TOO_LARGE,
            ),
            (
                WebPushOutcome::BadRequest { status: 400 },
                ATTEMPT_STATUS_WEB_BAD_REQUEST,
            ),
            (
                WebPushOutcome::Transient {
                    kind: waddle_xmpp::push::types::TransientFailure::Network,
                },
                ATTEMPT_STATUS_WEB_TRANSIENT,
            ),
        ] {
            assert_eq!(outcome_to_attempt_status(&outcome), expected);
        }
    }

    #[test]
    fn skip_reason_status_never_looks_delivered() {
        for reason in [
            DeviceSkipReason::MissingProviderMaterial,
            DeviceSkipReason::UnsealFailed,
            DeviceSkipReason::InvalidEndpoint,
            DeviceSkipReason::InvalidSubscriptionKeys,
        ] {
            assert_ne!(
                skip_reason_to_attempt_status(reason),
                ATTEMPT_STATUS_WEB_DELIVERED,
                "a non-deliverable Web Push row must not look delivered"
            );
        }
    }

    #[test]
    fn push_class_for_db_value_routes_dm_classes_to_dm_bucket() {
        assert_eq!(push_class_for_db_value("dm"), PushClass::DirectMessage);
        assert_eq!(
            push_class_for_db_value("dm_mention"),
            PushClass::DirectMessage
        );
        assert_eq!(
            push_class_for_db_value("personal_mention"),
            PushClass::Mention
        );
    }
}
