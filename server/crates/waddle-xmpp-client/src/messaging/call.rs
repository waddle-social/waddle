//! Inbound A/V call event types + parser.
//!
//! Detects two shapes the client receives during a call:
//!
//! 1. **XEP-0353 Jingle Message Initiation** envelopes carried on
//!    `<message>` stanzas — `<propose>`, `<ringing>`, `<proceed>`,
//!    `<reject>`, `<retract>`, `<finish>`. These drive the ringing UI before
//!    media starts.
//! 2. **XEP-0166 Jingle session control** carried on `<iq type='set'>`
//!    stanzas — `session-initiate`, `session-accept`,
//!    `session-terminate`. The server's Jingle handler rewrites the
//!    `urn:waddle:transports:livekit:0` transport with a populated
//!    [`LiveKitJoin`] before forwarding, so the typed event below
//!    carries the credentials a `livekit-client` SDK needs directly.
//!
//! The parser intentionally returns typed Waddle values rather than
//! raw [`minidom::Element`] so the client UI layer doesn't have to
//! know XML.

use jid::{FullJid, Jid};
use minidom::Element;
use xmpp_parsers::jingle::{Reason as JingleReason, SessionId};
use xmpp_parsers::message::{Message, MessageType};

use crate::StanzaError;

/// Media kinds offered or accepted on a call. Inferred from the
/// JMI `<description media='…'/>` child or from the Jingle content
/// list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallMedia {
    /// Whether this call supports audio media.
    pub audio: bool,
    /// Whether this call supports video media.
    pub video: bool,
}

impl CallMedia {
    /// Create media capabilities with both audio and video disabled.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            audio: false,
            video: false,
        }
    }
    /// Create media capabilities with audio enabled and video disabled.
    #[must_use]
    pub const fn audio_only() -> Self {
        Self {
            audio: true,
            video: false,
        }
    }
    /// Create media capabilities with audio and video enabled.
    #[must_use]
    pub const fn audio_video() -> Self {
        Self {
            audio: true,
            video: true,
        }
    }
}

/// LiveKit join credentials extracted from the server-issued
/// `urn:waddle:transports:livekit:0` transport. Fields are plain
/// `String` because they cross the WASM boundary into JavaScript /
/// the `livekit-client` SDK; the typed XMPP layer never compares or
/// re-parses them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveKitJoin {
    /// Resource URL exposed to the host or user.
    pub url: String,
    /// Bare JID of the room in scope.
    pub room: String,
    /// Service identity selected from discovery results.
    pub identity: String,
    /// Opaque token used to authorize or correlate this operation.
    pub token: String,
}

// `xmpp_parsers::jingle::Reason` is `PartialEq` but not `Eq`, so the
// enum drops `Eq` to compose. Equality semantics are unchanged for
// the call-event use cases (we compare variants and IDs, never any
// f-prefixed numerics).
#[derive(Debug, Clone, PartialEq)]
/// Call proposal, response, and session actions recognized by the message parser.
#[non_exhaustive]
pub enum CallEventKind {
    /// Propose a call session to the recipient.
    Propose {
        /// Media types supported by this call.
        media: CallMedia,
    },
    /// The recipient indicates that the incoming call is ringing.
    Ringing,
    /// Accept the call proposal and proceed with session establishment.
    Proceed,
    /// Reject the incoming call proposal.
    Reject {
        /// Human-readable explanation for the operation.
        reason: Option<JingleReason>,
        /// Stable secondary value used to order entries with matching timestamps.
        tie_break: bool,
    },
    /// Retract an item from the selected PubSub node.
    Retract {
        /// Human-readable explanation for the operation.
        reason: Option<JingleReason>,
        /// Stable secondary value used to order entries with matching timestamps.
        tie_break: bool,
    },
    /// Finish the active command session.
    Finish {
        /// Human-readable explanation for the operation.
        reason: Option<JingleReason>,
        /// Replacement room JID advertised when the room was destroyed.
        migrated_to: Option<SessionId>,
    },
    /// Initiate a media session with the recipient.
    SessionInitiate {
        /// Join control payload for the call session.
        join: LiveKitJoin,
        /// Media types supported by this call.
        media: CallMedia,
    },
    /// Accept the incoming media session.
    SessionAccept {
        /// Join control payload for the call session.
        join: LiveKitJoin,
        /// Media types supported by this call.
        media: CallMedia,
    },
    /// XEP-0166 §7.4 session-terminate. `reason` is the typed
    /// `JingleReason` condition; unknown wire conditions are
    /// surfaced as `None` (the parser drops untyped strings rather
    /// than passing them through — typed-payloads hard rule in
    /// `CLAUDE.md`).
    SessionTerminate {
        /// Human-readable explanation for the operation.
        reason: Option<JingleReason>,
    },
}

#[derive(Debug, Clone, PartialEq)]
/// Parsed incoming call-control action together with sender and recipient identities.
pub struct InboundCallEvent {
    /// The originator JID, preserved as-sent by the server's `from`
    /// stamp. For `<propose/>` and Jingle session-initiate this is
    /// the initiator's *full* JID — XEP-0353 §0.5 / §0.6 require
    /// JMI responses (`<proceed/>`, `<reject/>`, `<retract/>`,
    /// `<finish/>`) and Jingle session-accept / session-terminate
    /// to be addressed to that full JID so the originating resource
    /// receives the answer, not every resource of the bare JID.
    pub from: Jid,
    /// The original stanza recipient, when present. Message carbons
    /// need this to let sibling resources associate self-originated
    /// JMI events with the peer conversation.
    pub to: Option<Jid>,
    /// Call-session identifier used to correlate call signals.
    pub sid: SessionId,
    /// Discriminator selecting the interpretation of this payload.
    pub kind: CallEventKind,
}

const NS_JINGLE: &str = "urn:xmpp:jingle:1";
/// XEP-0166 §10: namespace of the Jingle-specific error conditions.
const NS_JINGLE_ERRORS: &str = "urn:xmpp:jingle:errors:1";
const NS_JINGLE_MESSAGE: &str = "urn:xmpp:jingle-message:0";
const NS_JINGLE_RTP: &str = "urn:xmpp:jingle:apps:rtp:1";
const NS_MUJI: &str = "urn:xmpp:jingle:muji:0";
/// Waddle LiveKit Jingle transport (`urn:waddle:*`: no XEP transport applies).
pub const NS_WADDLE_LIVEKIT_TRANSPORT: &str = "urn:waddle:transports:livekit:0";
/// XEP-0334 Message Processing Hints namespace. The `<store/>` hint
/// is mandatory on every JMI envelope per XEP-0353 §3 so MAM
/// archives keep the call timeline reconstructible even when the
/// stanza carries no body.
const NS_HINTS: &str = "urn:xmpp:hints";

/// Parse a `<message>` stanza for a JMI envelope. Returns `None`
/// when no `urn:xmpp:jingle-message:0` child is present.
#[must_use]
pub fn parse_jmi_message(stanza: &Element) -> Option<InboundCallEvent> {
    if stanza.name() != "message" || stanza.attr("type") == Some("error") {
        return None;
    }
    let from = stanza.attr("from").and_then(|s| s.parse::<Jid>().ok())?;
    let to = stanza.attr("to").and_then(|s| s.parse::<Jid>().ok());

    for child in stanza.children() {
        if child.ns() != NS_JINGLE_MESSAGE {
            continue;
        }
        let sid = SessionId(child.attr("id")?.to_string());
        let kind = match child.name() {
            "propose" => CallEventKind::Propose {
                media: media_from_descriptions(child),
            },
            "ringing" => CallEventKind::Ringing,
            "proceed" => CallEventKind::Proceed,
            "reject" => CallEventKind::Reject {
                reason: extract_jmi_reason(child),
                tie_break: has_tie_break(child),
            },
            "retract" => CallEventKind::Retract {
                reason: extract_jmi_reason(child),
                tie_break: has_tie_break(child),
            },
            "finish" => CallEventKind::Finish {
                reason: extract_jmi_reason(child),
                migrated_to: extract_migrated_to(child),
            },
            _ => continue,
        };
        return Some(InboundCallEvent {
            from,
            to: to.clone(),
            sid,
            kind,
        });
    }
    None
}

/// Parse an `<iq>` stanza for a Jingle payload. Returns `None` when
/// no `urn:xmpp:jingle:1` child is present.
#[must_use]
pub fn parse_jingle_iq(stanza: &Element) -> Option<InboundCallEvent> {
    if stanza.name() != "iq" {
        return None;
    }
    let from = stanza.attr("from").and_then(|s| s.parse::<Jid>().ok())?;
    let to = stanza.attr("to").and_then(|s| s.parse::<Jid>().ok());
    let jingle = stanza
        .children()
        .find(|c| c.name() == "jingle" && c.ns() == NS_JINGLE)?;
    let sid = SessionId(jingle.attr("sid")?.to_string());
    let action = jingle.attr("action")?;

    let kind = match action {
        "session-initiate" | "session-accept" => {
            let join = extract_livekit_join(jingle)?;
            let media = media_from_contents(jingle);
            if action == "session-initiate" {
                CallEventKind::SessionInitiate { join, media }
            } else {
                CallEventKind::SessionAccept { join, media }
            }
        }
        "session-terminate" => CallEventKind::SessionTerminate {
            reason: extract_terminate_reason(jingle),
        },
        _ => return None,
    };
    Some(InboundCallEvent {
        from,
        to,
        sid,
        kind,
    })
}

/// Convenience dispatcher: try JMI first, then Jingle.
#[must_use]
pub fn parse_call_event(stanza: &Element) -> Option<InboundCallEvent> {
    parse_jmi_message(stanza).or_else(|| parse_jingle_iq(stanza))
}

fn media_from_descriptions(envelope: &Element) -> CallMedia {
    let mut media = CallMedia::none();
    for desc in envelope.children() {
        if desc.name() != "description" || desc.ns() != NS_JINGLE_RTP {
            continue;
        }
        match desc.attr("media") {
            Some("audio") => media.audio = true,
            Some("video") => media.video = true,
            _ => {}
        }
    }
    media
}

fn media_from_contents(jingle: &Element) -> CallMedia {
    let mut media = CallMedia::none();
    for content in jingle.children() {
        if content.name() != "content" {
            continue;
        }
        for desc in content.children() {
            if desc.name() != "description" || desc.ns() != NS_JINGLE_RTP {
                continue;
            }
            match desc.attr("media") {
                Some("audio") => media.audio = true,
                Some("video") => media.video = true,
                _ => {}
            }
        }
    }
    media
}

fn extract_livekit_join(jingle: &Element) -> Option<LiveKitJoin> {
    let transport = jingle
        .children()
        .filter(|content| content.name() == "content")
        .flat_map(Element::children)
        .find(|transport| transport.is("transport", NS_WADDLE_LIVEKIT_TRANSPORT))?;
    parse_livekit_transport(transport)
}

/// The join credentials of an issued `urn:waddle:transports:livekit:0`
/// transport; `None` for its empty request form.
fn parse_livekit_transport(transport: &Element) -> Option<LiveKitJoin> {
    let url = transport.attr("url")?.to_string();
    let room = transport.attr("room")?.to_string();
    let identity = transport.attr("identity")?.to_string();
    let token = transport
        .get_child("token", NS_WADDLE_LIVEKIT_TRANSPORT)?
        .text();
    Some(LiveKitJoin {
        url,
        room,
        identity,
        token,
    })
}

/// Build the `urn:waddle:call-token:0` request (#3721) that asks the user's
/// own server, `server_domain`, for a fresh join token for the live 1:1
/// session `sid` with `peer`.
#[must_use]
pub fn build_call_token_refresh(
    server_domain: &str,
    request_id: &str,
    sid: &SessionId,
    peer: &FullJid,
) -> Element {
    let request = waddle_xmpp_core::waddle_call_token::CallTokenRefresh {
        sid: sid.clone(),
        peer: peer.clone(),
    };
    Element::builder("iq", "jabber:client")
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), request_id)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), server_domain)
        .append(Element::from(&request))
        .build()
}

/// The join credentials a `urn:waddle:call-token:0` result IQ carries.
#[must_use]
pub fn parse_call_token_refresh_result(iq: &Element) -> Option<LiveKitJoin> {
    parse_livekit_transport(iq.get_child("transport", NS_WADDLE_LIVEKIT_TRANSPORT)?)
}

/// Pull the typed XEP-0166 §7.4 condition out of a `<reason/>`
/// child. Unknown condition names (e.g. a non-conforming server)
/// resolve to `None` rather than passing through as an opaque
/// string — the typed-payloads hard rule says protocol data
/// crosses the parser boundary as typed values exactly once, and
/// the untyped form is dropped immediately.
fn extract_terminate_reason(jingle: &Element) -> Option<JingleReason> {
    let reason = jingle.children().find(|c| c.name() == "reason")?;
    let condition = reason.children().next()?;
    jingle_reason_from_wire_name(condition.name())
}

fn extract_jmi_reason(envelope: &Element) -> Option<JingleReason> {
    let reason = envelope
        .children()
        .find(|c| c.name() == "reason" && c.ns() == NS_JINGLE)?;
    let condition = reason.children().next()?;
    jingle_reason_from_wire_name(condition.name())
}

fn has_tie_break(envelope: &Element) -> bool {
    envelope
        .children()
        .any(|c| c.name() == "tie-break" && c.ns() == NS_JINGLE_MESSAGE)
}

fn extract_migrated_to(envelope: &Element) -> Option<SessionId> {
    envelope
        .children()
        .find(|c| c.name() == "migrated" && c.ns() == NS_JINGLE_MESSAGE)
        .and_then(|c| c.attr("to"))
        .map(|to| SessionId(to.to_string()))
}

/// Canonical XEP-0166 §7.4 wire name for a typed `JingleReason`.
/// Public so wasm/FFI consumers can emit the typed value as the
/// stable XEP-defined string when crossing into untyped languages
/// (the JS side carries it as a string; UniFFI carries the typed
/// enum and never needs this).
#[must_use]
pub fn jingle_reason_wire_name(reason: JingleReason) -> &'static str {
    match reason {
        JingleReason::AlternativeSession { .. } => "alternative-session",
        JingleReason::Busy => "busy",
        JingleReason::Cancel => "cancel",
        JingleReason::ConnectivityError => "connectivity-error",
        JingleReason::Decline => "decline",
        JingleReason::Expired => "expired",
        JingleReason::FailedApplication => "failed-application",
        JingleReason::FailedTransport => "failed-transport",
        JingleReason::GeneralError => "general-error",
        JingleReason::Gone => "gone",
        JingleReason::IncompatibleParameters => "incompatible-parameters",
        JingleReason::MediaError => "media-error",
        JingleReason::SecurityError => "security-error",
        JingleReason::Success => "success",
        JingleReason::Timeout => "timeout",
        JingleReason::UnsupportedApplications => "unsupported-applications",
        JingleReason::UnsupportedTransports => "unsupported-transports",
    }
}

/// Parse a XEP-0166 §7.4 wire condition name back into a typed
/// `JingleReason`. xmpp-parsers 0.22 dropped the `FromStr` impl on
/// `Reason`, so we own the table here. Unknown names resolve to
/// `None` per the typed-payloads hard rule (no opaque-string
/// fallback into typed code).
#[must_use]
pub fn jingle_reason_from_wire_name(name: &str) -> Option<JingleReason> {
    Some(match name {
        "alternative-session" => JingleReason::AlternativeSession { sid: None },
        "busy" => JingleReason::Busy,
        "cancel" => JingleReason::Cancel,
        "connectivity-error" => JingleReason::ConnectivityError,
        "decline" => JingleReason::Decline,
        "expired" => JingleReason::Expired,
        "failed-application" => JingleReason::FailedApplication,
        "failed-transport" => JingleReason::FailedTransport,
        "general-error" => JingleReason::GeneralError,
        "gone" => JingleReason::Gone,
        "incompatible-parameters" => JingleReason::IncompatibleParameters,
        "media-error" => JingleReason::MediaError,
        "security-error" => JingleReason::SecurityError,
        "success" => JingleReason::Success,
        "timeout" => JingleReason::Timeout,
        "unsupported-applications" => JingleReason::UnsupportedApplications,
        "unsupported-transports" => JingleReason::UnsupportedTransports,
        _ => return None,
    })
}
// ---------------------------------------------------------------------
// Outbound builders
//
// These mirror the inbound parsers above so the chat UI can originate
// the same wire shapes it can already decode. Returned values are
// `minidom::Element`s ready to be wrapped in a `<message>` or `<iq>`
// envelope by the wasm send pipeline.
//
// The server is the one that mints LiveKit join tokens, so outbound
// transports are always built in the **request** shape (empty
// `<transport xmlns='urn:waddle:transports:livekit:0'/>`); the server's
// Jingle handler rewrites them with a populated transport before
// forwarding to the peer.

/// Build a `<propose/>` JMI body for a 1:1 call. The propose carries
/// one `<description/>` per offered media kind so the responder's UI
/// can show "audio call" vs. "video call" without waiting for the
/// session-initiate.
#[must_use]
pub fn build_propose(sid: &SessionId, media: CallMedia) -> Element {
    let mut builder = Element::builder("propose", NS_JINGLE_MESSAGE)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), sid.0.as_str());
    if media.audio {
        builder = builder.append(rtp_description_element("audio"));
    }
    if media.video {
        builder = builder.append(rtp_description_element("video"));
    }
    builder.build()
}

/// Build an XEP-0353 proceed signal accepting the identified call proposal.
#[must_use]
pub fn build_proceed(sid: &SessionId) -> Element {
    Element::builder("proceed", NS_JINGLE_MESSAGE)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), sid.0.as_str())
        .build()
}

/// Build an XEP-0353 ringing signal for the identified call proposal.
#[must_use]
pub fn build_ringing(sid: &SessionId) -> Element {
    Element::builder("ringing", NS_JINGLE_MESSAGE)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), sid.0.as_str())
        .build()
}

/// Whether an XEP-0353 `<reject/>` or `<retract/>` carries a `<tie-break/>` marker.
///
/// Intentionally exhaustive: the two variants replace a bare tie-break boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TieBreak {
    /// Include the XEP-0353 `<tie-break/>` child.
    Marked,
    /// Omit the tie-break marker.
    Plain,
}

impl TieBreak {
    /// Whether the marker should be written.
    #[must_use]
    pub const fn is_marked(self) -> bool {
        matches!(self, Self::Marked)
    }
}

/// Build an XEP-0353 rejection carrying the SHOULD `<busy/>` reason, without a tie-break marker.
#[must_use]
pub fn build_reject(sid: &SessionId) -> Element {
    build_reject_with_options(sid, Some(JingleReason::Busy), TieBreak::Plain)
}

/// Build an XEP-0353 rejection with an optional Jingle reason and tie-break marker.
#[must_use]
pub fn build_reject_with_options(
    sid: &SessionId,
    reason: Option<JingleReason>,
    tie_break: TieBreak,
) -> Element {
    let mut builder = Element::builder("reject", NS_JINGLE_MESSAGE)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), sid.0.as_str())
        .append_all(reason.map(reason_element));
    if tie_break.is_marked() {
        builder = builder.append(Element::builder("tie-break", NS_JINGLE_MESSAGE).build());
    }
    builder.build()
}

/// Build an XEP-0353 proposal withdrawal carrying the SHOULD `<cancel/>` reason, without a tie-break marker.
#[must_use]
pub fn build_retract(sid: &SessionId) -> Element {
    build_retract_with_options(sid, Some(JingleReason::Cancel), TieBreak::Plain)
}

/// Build an XEP-0353 proposal withdrawal with an optional Jingle reason and tie-break marker.
#[must_use]
pub fn build_retract_with_options(
    sid: &SessionId,
    reason: Option<JingleReason>,
    tie_break: TieBreak,
) -> Element {
    let mut builder = Element::builder("retract", NS_JINGLE_MESSAGE)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), sid.0.as_str())
        .append_all(reason.map(reason_element));
    if tie_break.is_marked() {
        builder = builder.append(Element::builder("tie-break", NS_JINGLE_MESSAGE).build());
    }
    builder.build()
}

/// Build an XEP-0353 session-finish signal carrying the SHOULD `<success/>` reason.
#[must_use]
pub fn build_finish(sid: &SessionId) -> Element {
    build_finish_with_reason(sid, Some(JingleReason::Success))
}

/// Build an XEP-0353 session-finish signal with an optional Jingle reason.
#[must_use]
pub fn build_finish_with_reason(sid: &SessionId, reason: Option<JingleReason>) -> Element {
    build_finish_with_options(sid, reason, None)
}

/// Build an XEP-0353 session-finish signal with optional reason and replacement-session identity.
#[must_use]
pub fn build_finish_with_options(
    sid: &SessionId,
    reason: Option<JingleReason>,
    migrated_to: Option<&SessionId>,
) -> Element {
    let mut builder = Element::builder("finish", NS_JINGLE_MESSAGE)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), sid.0.as_str())
        .append_all(reason.map(reason_element));
    if let Some(to) = migrated_to {
        builder = builder.append(
            Element::builder("migrated", NS_JINGLE_MESSAGE)
                .attr(minidom::rxml::xml_ncname!("to").to_owned(), to.0.as_str())
                .build(),
        );
    }
    builder.build()
}

/// Build a session-finish signal identifying the reason and replacement session.
#[must_use]
pub fn build_finish_migrated(
    sid: &SessionId,
    reason: JingleReason,
    migrated_to: &SessionId,
) -> Element {
    build_finish_with_options(sid, Some(reason), Some(migrated_to))
}

fn reason_element(reason: JingleReason) -> Element {
    Element::builder("reason", NS_JINGLE)
        .append(Element::builder(jingle_reason_wire_name(reason), NS_JINGLE).build())
        .build()
}

/// Wrap a JMI body (`<propose/>` / `<proceed/>` / `<reject/>` /
/// `<retract/>` / `<finish/>`) in the XEP-0353 §3-conformant
/// `<message type='chat'>` envelope. The envelope MUST be `type='chat'`
/// and MUST carry the XEP-0334 `<store/>` hint so MAM archives keep
/// the call timeline reconstructible even when the body is empty.
///
/// The envelope is constructed via the typed
/// [`xmpp_parsers::message::Message`] so `type='chat'` flows through the
/// dedicated `MessageType::Chat` variant instead of an ad-hoc attribute
/// (typed-payloads rule). The store hint is the only payload Waddle
/// adds — the JMI body itself is appended next so the responder's
/// parser still sees it as the first non-hint child.
#[must_use]
pub fn wrap_jmi_message(to: &Jid, jmi: Element) -> Element {
    let mut msg = Message::new_with_type(MessageType::Chat, Some(to.clone()));
    msg.payloads.push(store_hint_element());
    msg.payloads.push(jmi);
    Element::from(msg)
}

fn store_hint_element() -> Element {
    Element::builder("store", NS_HINTS).build()
}

/// Build the `<jingle/>` body of a session-initiate IQ. The
/// `initiator` attribute is required so the receiving server's Jingle
/// handler can verify the call originator and namespace the LiveKit
/// room scope. One `<content/>` per offered media kind, each
/// carrying an empty Waddle LiveKit transport for the server to
/// populate.
#[must_use]
pub fn build_session_initiate(sid: &SessionId, initiator: &FullJid, media: CallMedia) -> Element {
    let mut builder = Element::builder("jingle", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("action").to_owned(),
            "session-initiate",
        )
        .attr(
            minidom::rxml::xml_ncname!("initiator").to_owned(),
            initiator.to_string(),
        )
        .attr(minidom::rxml::xml_ncname!("sid").to_owned(), sid.0.as_str());
    if media.audio {
        builder = builder.append(content_element("audio"));
    }
    if media.video {
        builder = builder.append(content_element("video"));
    }
    builder.build()
}

/// Build the `<jingle/>` body of a session-accept IQ. Per
/// XEP-0166 §7.1 the `responder` attribute names the accepting
/// party. The `initiator` attribute is intentionally omitted
/// because XEP-0166 recommends it only for `session-initiate` and
/// says recipients should ignore it on other actions.
#[must_use]
pub fn build_session_accept(sid: &SessionId, responder: &FullJid, media: CallMedia) -> Element {
    let mut builder = Element::builder("jingle", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("action").to_owned(),
            "session-accept",
        )
        .attr(
            minidom::rxml::xml_ncname!("responder").to_owned(),
            responder.to_string(),
        )
        .attr(minidom::rxml::xml_ncname!("sid").to_owned(), sid.0.as_str());
    if media.audio {
        builder = builder.append(content_element("audio"));
    }
    if media.video {
        builder = builder.append(content_element("video"));
    }
    builder.build()
}

/// Build the `<jingle/>` body of a session-terminate IQ. `reason`
/// is one of the XEP-0166 §7.4 condition values; `None` omits the
/// `<reason/>` child. Using the typed [`xmpp_parsers::jingle::Reason`]
/// enum here means we cannot ship a malformed condition over the
/// wire even if a string argument got mishandled at a higher layer.
#[must_use]
pub fn build_session_terminate(
    sid: &SessionId,
    reason: Option<xmpp_parsers::jingle::Reason>,
) -> Element {
    let mut builder = Element::builder("jingle", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("action").to_owned(),
            "session-terminate",
        )
        .attr(minidom::rxml::xml_ncname!("sid").to_owned(), sid.0.as_str());
    if let Some(condition) = reason {
        let reason_elem = Element::builder("reason", NS_JINGLE)
            .append(Element::from(condition))
            .build();
        builder = builder.append(reason_elem);
    }
    builder.build()
}

fn rtp_description_element(media: &str) -> Element {
    rtp_description_builder(media).build()
}

/// RTP description with the Waddle payload types (XEP-0167 §3.2; RFC 3264
/// offer/answer): Opus 111/48000/2 for audio, VP8 96/90000 for video.
fn rtp_description_builder(media: &str) -> minidom::element::ElementBuilder {
    // XEP-0167 §3.3: advertise `<rtcp-mux/>` on every RTP description.
    // LiveKit multiplexes RTP and RTCP on a single port and refuses
    // separate RTCP, so omitting this is a protocol downgrade against
    // every modern WebRTC peer.
    let mut description = Element::builder("description", NS_JINGLE_RTP)
        .attr(minidom::rxml::xml_ncname!("media").to_owned(), media);
    if let Some(payload) = payload_type_element(media) {
        description = description.append(payload);
    }
    description.append(Element::builder("rtcp-mux", NS_JINGLE_RTP).build())
}

fn payload_type_element(media: &str) -> Option<Element> {
    match media {
        "audio" => Some(
            Element::builder("payload-type", NS_JINGLE_RTP)
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), "111")
                .attr(minidom::rxml::xml_ncname!("name").to_owned(), "opus")
                .attr(minidom::rxml::xml_ncname!("clockrate").to_owned(), "48000")
                .attr(minidom::rxml::xml_ncname!("channels").to_owned(), "2")
                .build(),
        ),
        "video" => Some(
            Element::builder("payload-type", NS_JINGLE_RTP)
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), "96")
                .attr(minidom::rxml::xml_ncname!("name").to_owned(), "VP8")
                .attr(minidom::rxml::xml_ncname!("clockrate").to_owned(), "90000")
                .build(),
        ),
        _ => None,
    }
}

fn content_element(media: &str) -> Element {
    Element::builder("content", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("creator").to_owned(),
            "initiator",
        )
        .attr(minidom::rxml::xml_ncname!("name").to_owned(), media)
        .append(rtp_description_element(media))
        .append(Element::builder("transport", NS_WADDLE_LIVEKIT_TRANSPORT).build())
        .build()
}

/// Build the typed Muji `<content/>` advertised inside a Jingle
/// session-initiate to the SFU mixer. This mirrors the MUC presence
/// Muji content shape, but the Jingle content lives in the
/// `urn:xmpp:jingle:1` namespace and includes the empty Waddle LiveKit
/// transport placeholder the server rewrites with join credentials.
#[must_use]
pub fn build_muji_jingle_content(media: &str) -> Element {
    let description = rtp_description_builder(media);

    Element::builder("content", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("creator").to_owned(),
            "initiator",
        )
        .attr(minidom::rxml::xml_ncname!("name").to_owned(), media)
        .attr(minidom::rxml::xml_ncname!("senders").to_owned(), "both")
        .append(description.build())
        .append(Element::builder("transport", NS_WADDLE_LIVEKIT_TRANSPORT).build())
        .build()
}

/// Video content advertised on a Muji session-initiate. Audio is always included.
///
/// Intentionally exhaustive: the two variants replace a bare video boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MujiSessionVideo {
    /// Advertise audio only.
    AudioOnly,
    /// Advertise audio and video.
    WithVideo,
}

impl MujiSessionVideo {
    /// Whether a video content description should be written.
    #[must_use]
    pub const fn includes_video(self) -> bool {
        matches!(self, Self::WithVideo)
    }
}

/// Build a Jingle session-initiate with the Muji room marker, audio content, and optional video content.
#[must_use]
pub fn build_muji_session_initiate(
    sid: &SessionId,
    initiator: &FullJid,
    room_jid: &str,
    video: MujiSessionVideo,
) -> Element {
    let muji = Element::builder("muji", NS_MUJI)
        .attr(minidom::rxml::xml_ncname!("room").to_owned(), room_jid)
        .build();
    let mut jingle = Element::builder("jingle", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("action").to_owned(),
            "session-initiate",
        )
        .attr(minidom::rxml::xml_ncname!("sid").to_owned(), sid.0.as_str())
        .attr(
            minidom::rxml::xml_ncname!("initiator").to_owned(),
            initiator.to_string(),
        )
        .append(muji)
        .append(build_muji_jingle_content("audio"));
    if video.includes_video() {
        jingle = jingle.append(build_muji_jingle_content("video"));
    }
    jingle.build()
}

/// Build a Jingle session-terminate with the Muji room marker and success reason.
#[must_use]
pub fn build_muji_session_terminate(room_jid: &str, sid: &SessionId) -> Element {
    let muji = Element::builder("muji", NS_MUJI)
        .attr(minidom::rxml::xml_ncname!("room").to_owned(), room_jid)
        .build();
    let reason = Element::builder("reason", NS_JINGLE)
        .append(Element::builder("success", NS_JINGLE).build())
        .build();
    Element::builder("jingle", NS_JINGLE)
        .attr(
            minidom::rxml::xml_ncname!("action").to_owned(),
            "session-terminate",
        )
        .attr(minidom::rxml::xml_ncname!("sid").to_owned(), sid.0.as_str())
        .append(muji)
        .append(reason)
        .build()
}

/// Whether the server's error reply to a `session-terminate` says the
/// session was already gone, which is the state the terminate asked
/// for. Two replies of the Waddle server mean that:
///
/// - `<item-not-found/>` with XEP-0166 `<unknown-session/>`: the server
///   holds no session for this `sid`, for example after it restarted
///   while the call kept running on its media connection;
/// - `<forbidden/>` with the fixed text below: the server still tracks
///   the call for others, but the sender is no longer a participant.
///
/// Any other error is a real failure.
#[must_use]
pub fn terminate_found_no_session(err: &StanzaError) -> bool {
    let unknown_session = err.condition == "item-not-found"
        && err
            .application_condition
            .as_ref()
            .is_some_and(|app| app.namespace == NS_JINGLE_ERRORS && app.name == "unknown-session");
    unknown_session
        || (err.condition == "forbidden"
            && err.text.as_deref() == Some("Jingle terminator is not a participant in this call"))
}

#[cfg(test)]
mod tests;
