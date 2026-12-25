//! The rooms of this deployment as occupants at other servers use them
//! (ADR-0020 D10; XEP-0045 with XEP-0030, XEP-0199, XEP-0410 and XEP-0313).
//!
//! The S2S router hands each stanza a remote principal addressed to the MUC
//! service to [`WebSocketLocalRooms`], which decides it for that principal
//! on the evidence of the stream that carried it and answers with typed
//! stanzas. Nothing here is a session: a remote principal holds no account,
//! no connection and no roster on this deployment, and every decision for
//! it names its stream's evidence ([`PrincipalEvidence::of`]), so that
//! peer admission (D1) and the trusted-home rule (D8) are evaluated where
//! the effect happens:
//!
//! - a room an enrolled host-grant scope manages decides from its canonical
//!   grants, as honoured for that evidence, behind the revocation fence;
//! - any other room keeps its own checks, on the standing those checks give
//!   the principal as the effect boundary honours it
//!   (`room_standing`): nothing for a domain that is not
//!   admitted, and no owner or admin standing unless a trusted home's
//!   `pkix` stream carried the request.
//!
//! What a remote principal may ask is narrower than what a session may:
//! joining, changing nickname and availability, leaving, sending to the
//! room, reading its archive, `disco#info`, `disco#items` and ping, and
//! administering the room (`muc#admin`, `muc#owner`, XEP-0425 moderation)
//! with a standing the effect boundary honours for its stream. Private
//! messages, invitations, voice requests and every extension of this
//! deployment (calls, pins, hats, commands, forum actions, channel mentions) are
//! refused or dropped. Presence and messages from a remote occupant
//! are rebuilt from an allowlist before the room sees them
//! ([`reduced_presence`], [`reduced_message`]): what is not named there
//! does not reach the room's pipeline, whose handlers act on payloads. An
//! occupant of another tenant of this process keeps its call marker and its
//! in-call markers, since it may join the room's call; one a stream brought
//! does not. A room names what it lets through at XEP-0045's "#traffic" node
//! ([`allowed_traffic`]).
//!
//! Which rooms a remote principal reaches follows XEP-0045 alone, as for a
//! local account: every room but a group conversation of this
//! deployment's accounts may be addressed and joined, subject to the
//! room's own admission (members-only, password, bans); only a public room
//! is listed in `disco#items`. A group conversation, and an address with
//! no room, answers as one that does not exist ([`no_such_room`]). The
//! room's host decides nothing more for a remote principal than peer
//! admission and, for a room an enrolled scope manages, its grants.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jid::{BareJid, FullJid, Jid};
use minidom::Element;
use waddle_xmpp::disco::{DISCO_INFO_NS, DISCO_ITEMS_NS};
use waddle_xmpp::ingress::{DigestContext, NormalizedTarget, TransportGeneration};
use waddle_xmpp::mam::{
    build_fin_iq, build_metadata_iq, build_query_form_iq, build_result_messages,
    is_mam_metadata_query, is_mam_query_form_request, parse_mam_query, MamArchiveKind,
    MamStorageError,
};
use waddle_xmpp::muc::presence::{NS_MUC, NS_MUC_USER};
use waddle_xmpp::muc::room_actor::{
    GetAffiliation, GetConfig, GetOccupantSessionGeneration, GetSeatedSessionGenerations,
    LeaveSessionSelector, PingSelfCheck,
};
use waddle_xmpp::muc::voice::{parse_voice_form, VoiceForm};
use waddle_xmpp::muc::MucRemovalCause;
use waddle_xmpp::protocol::room::archive::is_archivable;
use waddle_xmpp::xep::xep0050::NS_COMMANDS;
use waddle_xmpp::xep::xep0085::NS_CHATSTATES;
use waddle_xmpp::xep::xep0115::NS_CAPS;
use waddle_xmpp::xep::xep0272::{Muji, MujiContent, NS_MUJI};
use waddle_xmpp::xep::xep0308::NS_MESSAGE_CORRECT;
use waddle_xmpp::xep::xep0333::NS_CHAT_MARKERS;
use waddle_xmpp::xep::xep0372::{
    add_reference, extract_references_from_message, has_references, NS_REFERENCE,
};
use waddle_xmpp::xep::xep0424::NS_MESSAGE_RETRACT;
use waddle_xmpp::xep::xep0428::NS_FALLBACK;
use waddle_xmpp::xep::xep0444::NS_REACTIONS;
use waddle_xmpp::xep::xep0447::NS_SFS;
use waddle_xmpp::xep::xep0461::NS_REPLY;
use waddle_xmpp::xep::xep0513::{
    extract_explicit_mentions, mentions_exceed_threshold_from_parts, DEFAULT_MENTIONS_COUNT,
};
use waddle_xmpp::xep::xep_waddle_call_admission::NS_CALL_ADMISSION;
use waddle_xmpp::xep::xep_waddle_in_call::{
    build_in_call_presence_state_element, NS_WADDLE_IN_CALL,
};
use waddle_xmpp::Stanza;
use waddle_xmpp_core::presence::MucPresenceErrorKind;
use waddle_xmpp_core::xmpp_uri::xmpp_uri;
use xmpp_parsers::disco::{DiscoInfoResult, DiscoItemsQuery, DiscoItemsResult, Feature};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::{Message, MessageType};
use xmpp_parsers::presence::{Presence, Type as PresenceType};
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

use super::cleanup::{get_room_actor_result, is_muc_room_jid, sweep_abandoned_room_occupancy};
use super::frame::{ResponseBatch, ResponseFrame};
use super::handlers::iq::visitor_calls;
use super::handlers::iq::{
    muc_admin_for_remote, muc_disco_info_for_remote, muc_owner_or_moderation_for_remote,
    muc_rooms_for_remote, page_listing, NODE_MUC_TRAFFIC,
};
use super::handlers::muc_voice::{decide_voice_form, VoiceDecision, VoiceSender};
use super::handlers::presence::{
    extract_in_call_presence_state, get_managed_channel_for_room,
    handle_muc_join_with_ordered_relay, handle_muc_leave, host_grant_read_still_admitted_as,
    principal_witness, resolve_muc_room_archive_access_as, try_handle_muc_presence_update,
    MucJoinRequest, PresenceNickAuthority, RoomArchiveAccess,
};
use super::interpret_loop::build_interpret_deps;
use super::room_standing::privilege_counts;
use super::WebSocketState;
use crate::auth::Session;
use crate::ingress::{
    ImmediateSink, IngressPrincipal, IngressStreamIdentity, IngressSubmission, RemoteIngressTarget,
    RemoteOccupantPrincipal,
};
use crate::notification_activity::NotificationPresenceShow;
use crate::permissions::host_grant::{PrincipalEvidence, RoomGate, StreamEvidence};
use crate::s2s::route::{
    LocalRooms, RemotePrincipal, RoomOperation, RoomPlacement, RoomReplies, RoomRequest, Seat,
    SeatChange, SeatEnd, SERVICE_LISTING_LIMIT,
};
use crate::server::routes::interpret::effects::RoomExecutionPath;
use crate::server::routes::interpret::plan_remote_occupant_groupchat;

/// XEP-0045 status code 110: the presence is the occupant's own.
const STATUS_SELF: &str = "110";

/// Longest one ask of a room actor waits: below the router's budget for
/// one request (5 s by default), so that a room that does not answer in
/// time is answered for, as "cannot be told", before the router gives the
/// request up.
const ROOM_ASK_TIMEOUT: Duration = Duration::from_secs(2);

/// The most rooms one `disco#items` answer of the MUC service lists to an
/// account at another server; the rest are reached by paging (XEP-0059).
const MAX_LISTED_ROOMS: usize = 256;

/// Longest the effects of one accepted room message may take.
const MESSAGE_EFFECTS_TIMEOUT: Duration = Duration::from_secs(5);

/// Remote accounts whose archive allowance is kept. An account that finds
/// the table full of accounts still spending theirs is refused, so the
/// table never grows with the accounts a domain mints.
const ARCHIVE_WRITERS: usize = 65_536;

/// What one remote account may still have archived.
struct ArchiveAllowance {
    tokens: f64,
    refilled: Instant,
}

/// The archive allowances of remote accounts on this replica, keyed by
/// `(TenantId, BareJid)` so spending an allowance in one tenant never throttles
/// the same remote account in a sibling tenant.
struct ArchiveAllowances {
    allowances:
        Mutex<HashMap<waddle_broker_core::tenant_cache::TenantKey<BareJid>, ArchiveAllowance>>,
    /// Messages one remote account may have archived at once.
    burst: f64,
    /// Messages one remote account may have archived, on average each
    /// second.
    rate: f64,
}

impl ArchiveAllowances {
    fn new(limits: &crate::s2s::route::RouterLimits) -> Self {
        Self {
            allowances: Mutex::default(),
            burst: f64::from(limits.archive_write_burst),
            rate: f64::from(limits.archive_writes_per_second),
        }
    }

    /// Take one archived message of `account`'s allowance within `tenant_id`:
    /// `false` when it is spent, or when the table holds no place for the key.
    fn take(&self, tenant_id: &waddle_broker_core::identity::TenantId, account: &BareJid) -> bool {
        let key =
            waddle_broker_core::tenant_cache::TenantKey::new(tenant_id.clone(), account.clone());
        let now = Instant::now();
        let mut allowances = self
            .allowances
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if allowances.len() >= ARCHIVE_WRITERS && !allowances.contains_key(&key) {
            // An account whose allowance has refilled needs no entry.
            allowances.retain(|_, allowance| {
                now.duration_since(allowance.refilled).as_secs_f64() * self.rate
                    < self.burst - allowance.tokens
            });
            if allowances.len() >= ARCHIVE_WRITERS {
                return false;
            }
        }
        let allowance = allowances.entry(key).or_insert(ArchiveAllowance {
            tokens: self.burst,
            refilled: now,
        });
        let refill = now.duration_since(allowance.refilled).as_secs_f64() * self.rate;
        allowance.tokens = (allowance.tokens + refill).min(self.burst);
        allowance.refilled = now;
        if allowance.tokens >= 1.0 {
            allowance.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// A remote occupant's message was refused because its account had spent
/// its archive allowance.
fn archive_write_limited() {
    waddle_xmpp::counter_add!(
        "waddle.s2s.rooms.archive_writes.limited",
        "{stanza}",
        "Messages of remote occupants refused with resource-constraint because their account had spent its allowance of archived room messages.",
        1,
    );
}

/// Finds the replica that holds a room and carries a remote principal's
/// request there when it is another one.
///
/// A deployment of several replicas has one (its cluster's room claims and
/// relay); a single replica has none and decides every request itself.
#[async_trait]
pub trait RoomCarrier: Send + Sync {
    /// Where `stanza`, which `principal` addressed to `room`, is decided:
    /// here, or on the replica that holds `room`, which then took it with
    /// the facts of `principal`'s stream.
    async fn place(
        &self,
        room: &BareJid,
        principal: &RemotePrincipal,
        stanza: &Stanza,
    ) -> RoomPlacement;
}

/// [`LocalRooms`] over the WebSocket state's rooms, grants and archive.
///
/// It holds the state weakly: the state holds the router, which holds this.
pub struct WebSocketLocalRooms {
    state: Weak<WebSocketState>,
    archive_writes: ArchiveAllowances,
    carrier: Option<Arc<dyn RoomCarrier>>,
}

impl WebSocketLocalRooms {
    /// Host the rooms of `state` for remote occupants, carrying a request
    /// for a room another replica holds through `carrier`.
    pub fn new(
        state: &Arc<WebSocketState>,
        carrier: Option<Arc<dyn RoomCarrier>>,
        limits: &crate::s2s::route::RouterLimits,
    ) -> Self {
        Self {
            state: Arc::downgrade(state),
            archive_writes: ArchiveAllowances::new(limits),
            carrier,
        }
    }
}

/// The carrier of a replica of `state`'s deployment: its cluster's, when
/// the build clusters, and otherwise none.
fn cluster_carrier(state: &Arc<WebSocketState>) -> Option<Arc<dyn RoomCarrier>> {
    {
        let _ = state;
        None
    }
}

/// Have `router` host the rooms of `state` for remote occupants, with their
/// seats in `global`, the database every replica shares:
///
/// - the router hands what remote principals ask of the MUC service to
///   [`WebSocketLocalRooms`];
/// - a room's stanza for an occupant that holds no connection here is
///   offered to the router, which takes it only for a seat it holds;
/// - decisions that name a seated remote occupant without a request of its
///   own read the evidence its seat was admitted under.
///
/// A request for a room another replica holds is carried there by the
/// cluster's relay.
pub(crate) fn host_rooms(
    state: &Arc<WebSocketState>,
    router: &crate::s2s::route::S2sRouter,
    global: crate::db::Database,
) {
    host_rooms_carrying(state, router, global, cluster_carrier(state));
}

/// [`host_rooms`] with `carrier` in place of the cluster's.
pub(crate) fn host_rooms_carrying(
    state: &Arc<WebSocketState>,
    router: &crate::s2s::route::S2sRouter,
    global: crate::db::Database,
    carrier: Option<Arc<dyn RoomCarrier>>,
) {
    router.attach_rooms(
        Arc::new(WebSocketLocalRooms::new(state, carrier, &router.limits())),
        Arc::new(crate::s2s::route::SqlSeatStore::new(global)),
    );
    state
        .deps
        .protocol
        .connection_registry
        .set_foreign_delivery(Arc::new(SeatDelivery(router.clone())));
    // The S2S router is the process's, so its seats attach to the default
    // tenant's gate; the gate becomes process-wide when tenants get their
    // own ingress authorities (ADR-0022).
    let gate = state.ingress_for(&state.default_tenant()).host_grant_gate();
    gate.attach_seat_evidence(router.seats());
    // Decisions that name a seated remote occupant (its moderator role, an
    // owner or admin standing for its account) read the seats' evidence
    // through the surfaces' gate bound to this attachment gate. Binding the
    // gate already bound changes nothing.
    state.deps.app_state.host_grants.bind_attachment(gate);
}

/// Delivery of a room's stanzas to the seats of remote occupants.
struct SeatDelivery(crate::s2s::route::S2sRouter);

impl waddle_xmpp::registry::ForeignDelivery for SeatDelivery {
    fn takes(&self, recipient: &FullJid, stanza: &Stanza) -> bool {
        self.0.seats_recipient(recipient, stanza)
    }

    fn offer(&self, recipient: &FullJid, stanza: Stanza) -> Result<(), Box<Stanza>> {
        self.0.offer_to_seat(recipient, stanza)
    }
}

/// One request, as its handlers read it.
struct Asked<'a> {
    state: &'a Arc<WebSocketState>,
    archive_writes: &'a ArchiveAllowances,
    request: &'a RoomRequest,
    /// The address the stanza was sent to.
    to: &'a Jid,
    /// The sender's bare JID: the subject of every decision.
    account: BareJid,
    /// What the stream that carried the stanza proved.
    evidence: PrincipalEvidence,
}

fn error(type_: ErrorType, condition: DefinedCondition, text: &str) -> StanzaError {
    StanzaError::new(type_, condition, "en", text)
}

fn forbidden(text: &str) -> StanzaError {
    error(ErrorType::Auth, DefinedCondition::Forbidden, text)
}

fn unavailable() -> StanzaError {
    error(
        ErrorType::Cancel,
        DefinedCondition::ServiceUnavailable,
        "The request is not available to occupants from other servers.",
    )
}

/// The answer for a room a remote asker may not learn about: one that does
/// not exist, and a group conversation of this deployment's accounts. They
/// are answered alike, in condition, type and text, so the answer says
/// nothing about which.
fn no_such_room() -> StanzaError {
    error(
        ErrorType::Cancel,
        DefinedCondition::ItemNotFound,
        "Requested item not found.",
    )
}

fn internal() -> StanzaError {
    error(
        ErrorType::Wait,
        DefinedCondition::InternalServerError,
        "The room could not answer now; try again later.",
    )
}

/// A request that is not well formed, answered alike whatever it names.
fn bad_request() -> StanzaError {
    error(
        ErrorType::Modify,
        DefinedCondition::BadRequest,
        "The request is not well formed.",
    )
}

/// The error answering `stanza`, from the address it was sent to; `None`
/// for a stanza no error may answer (RFC 6120 §8.3.1) and for presence
/// other than an attempt to enter.
pub(crate) fn refuse(stanza: &Stanza, error: StanzaError) -> Vec<Stanza> {
    let reply = match stanza {
        Stanza::Iq(iq) => match iq.as_ref() {
            Iq::Get { .. } | Iq::Set { .. } => Some(Stanza::Iq(Box::new(Iq::Error {
                from: iq.to().cloned(),
                to: iq.from().cloned(),
                id: iq.id().to_owned(),
                payload: None,
                error,
            }))),
            Iq::Result { .. } | Iq::Error { .. } => None,
        },
        Stanza::Message(message) if message.type_ != MessageType::Error => {
            let mut reply = Message::error(message.from.clone());
            reply.from = message.to.clone();
            reply.id = message.id.clone();
            reply.payloads.push(Element::from(error));
            Some(Stanza::Message(reply))
        }
        Stanza::Presence(presence) if presence.type_ == PresenceType::None => {
            let mut reply = Presence::new(PresenceType::Error);
            reply.from = presence.to.clone();
            reply.to = presence.from.clone();
            reply.id = presence.id.clone();
            reply.payloads.push(Element::builder("x", NS_MUC).build());
            reply.payloads.push(Element::from(error));
            Some(Stanza::Presence(reply))
        }
        Stanza::Message(_) | Stanza::Presence(_) => None,
    };
    reply.into_iter().collect()
}

/// The result answering the request `iq`, from the address it was sent to.
fn result(iq: &Iq, payload: Option<Element>) -> Stanza {
    Stanza::Iq(Box::new(Iq::Result {
        from: iq.to().cloned(),
        to: iq.from().cloned(),
        id: iq.id().to_owned(),
        payload,
    }))
}

/// The frames a room handler written for WebSocket sessions returns are
/// that transport's wire form; they are read back into typed stanzas once,
/// here, before anything else sees them. `None` when one of them is not a
/// stanza: an answer read only in part must not be taken for the whole.
fn stanzas_of(frames: Vec<String>) -> Option<Vec<Stanza>> {
    frames
        .into_iter()
        .map(|frame| {
            let element = frame.parse::<Element>().ok()?;
            match element.name() {
                "message" => Message::try_from(element).ok().map(Stanza::Message),
                "presence" => Presence::try_from(element).ok().map(Stanza::Presence),
                "iq" => Iq::try_from(element)
                    .ok()
                    .map(|iq| Stanza::Iq(Box::new(iq))),
                _ => None,
            }
        })
        .collect()
}

/// The stanza a response frame of a session handler carries; `None` for
/// a frame that is no stanza, which no handler reached here produces.
fn stanza_of(frame: ResponseFrame) -> Option<Stanza> {
    match frame {
        ResponseFrame::Stanza(stanza) => Some(*stanza),
        ResponseFrame::Provenanced { frame, .. } | ResponseFrame::Replay { frame, .. } => {
            stanza_of(*frame)
        }
        ResponseFrame::Element(element) => match element.name() {
            "message" => Message::try_from(element).ok().map(Stanza::Message),
            "presence" => Presence::try_from(element).ok().map(Stanza::Presence),
            "iq" => Iq::try_from(element)
                .ok()
                .map(|iq| Stanza::Iq(Box::new(iq))),
            _ => None,
        },
        ResponseFrame::SmEnabled(_)
        | ResponseFrame::StreamError(_)
        | ResponseFrame::ProtectedSpace(_) => None,
    }
}

/// Most contents a visitor's `<muji/>` may advertise: a call has one audio
/// and one video content, and a screen share with sound as many again.
const MAX_VISITOR_MUJI_CONTENTS: usize = 4;

/// The call marker of `presence` as the room takes it from a visitor: what
/// it is preparing and the name, creator and media kind of each content.
/// Nothing else of the element is kept, neither the codecs a content lists
/// (the SFU negotiates them) nor a `room`, which belongs in Jingle only.
fn carried_muji(presence: &Presence) -> Result<Option<Element>, Box<StanzaError>> {
    let Some(sent) = presence
        .payloads
        .iter()
        .find(|payload| payload.is("muji", NS_MUJI))
    else {
        return Ok(None);
    };
    let refused = |text| Box::new(error(ErrorType::Modify, DefinedCondition::BadRequest, text));
    let muji = Muji::try_from(sent).map_err(|_| refused("Malformed <muji/>."))?;
    if muji.contents.len() > MAX_VISITOR_MUJI_CONTENTS {
        return Err(refused("Too many contents in <muji/>."));
    }
    let carried = Muji {
        room: None,
        preparing: muji.preparing,
        contents: muji
            .contents
            .into_iter()
            .map(|content| MujiContent::new(content.name.0, content.creator, content.media))
            .collect(),
    };
    Ok(Some(carried.to_element()))
}

/// A remote occupant's presence as the room sees it: its availability
/// (`show`, `status`, `priority`), its entity capabilities (XEP-0115) and,
/// for an attempt to enter, the bare `muc` element. Every other payload is
/// dropped, as XEP-0045 §18.1.1 lets a service do: the presence extensions
/// of this deployment (calls, hats) carry meaning only for its own
/// sessions, and a history request is not honoured.
///
/// A `muc#user` element is not carried inbound. XEP-0045 has the room, not
/// the occupant, author it (§7.2.2), the room strips one from a session's
/// presence before it adds its own, and the router reads the status codes
/// of the room's presence to follow a seat.
///
/// An occupant of another tenant of this process also brings its XEP-0272
/// `<muji/>`, rebuilt ([`carried_muji`]), and with it its raised hand and
/// its mute (`urn:waddle:in-call:0`): it may join the room's call
/// (`handlers::iq::visitor_calls`). `Err` when it sent one the room cannot
/// take, which must not pass for a presence without one: that is leaving
/// the call.
fn reduced_presence(
    presence: &Presence,
    evidence: PrincipalEvidence,
) -> Result<Presence, Box<StanzaError>> {
    let mut reduced = Presence::new(presence.type_.clone());
    reduced.from = presence.from.clone();
    reduced.to = presence.to.clone();
    reduced.id = presence.id.clone();
    reduced.show = presence.show.clone();
    reduced.statuses = presence.statuses.clone();
    reduced.priority = presence.priority.clone();
    if presence
        .payloads
        .iter()
        .any(|payload| payload.is("x", NS_MUC))
    {
        // The room's password (XEP-0045 §7.2.1) is the one child carried:
        // the room decides it, and the entering remote account has no other
        // way to answer it.
        let mut entering = Element::builder("x", NS_MUC);
        if let Some(password) = presence
            .payloads
            .iter()
            .find(|payload| payload.is("x", NS_MUC))
            .and_then(|payload| payload.get_child("password", NS_MUC))
        {
            entering = entering.append(password.clone());
        }
        reduced.payloads.push(entering.build());
    }
    if let Some(caps) = presence
        .payloads
        .iter()
        .find(|payload| payload.is("c", NS_CAPS))
    {
        // The element as XEP-0115 §4 defines it: its attributes, no child.
        let mut carried = Element::builder("c", NS_CAPS);
        for (name, value) in [
            (minidom::rxml::xml_ncname!("hash"), caps.attr("hash")),
            (minidom::rxml::xml_ncname!("node"), caps.attr("node")),
            (minidom::rxml::xml_ncname!("ver"), caps.attr("ver")),
            (minidom::rxml::xml_ncname!("ext"), caps.attr("ext")),
        ] {
            if let Some(value) = value {
                carried = carried.attr(name.to_owned(), value);
            }
        }
        reduced.payloads.push(carried.build());
    }
    if co_hosted(evidence) && presence.type_ == PresenceType::None {
        if let Some(muji) = carried_muji(presence)? {
            reduced.payloads.push(muji);
            let in_call = extract_in_call_presence_state(presence);
            if !in_call.is_empty() {
                reduced
                    .payloads
                    .push(build_in_call_presence_state_element(&in_call));
            }
        }
    }
    Ok(reduced)
}

/// Give the error presences among `replies` the id of the presence they
/// answer (RFC 6120 §8.1.3). The room's handlers build a refusal without
/// one: a session matches it by its addresses, while a server relaying it
/// to a client has only the id to go by.
fn with_request_id(mut replies: Vec<Stanza>, id: Option<&str>) -> Vec<Stanza> {
    let Some(id) = id else {
        return replies;
    };
    for reply in &mut replies {
        if let Stanza::Presence(presence) = reply {
            if presence.type_ == PresenceType::Error && presence.id.is_none() {
                presence.id = Some(id.to_owned());
            }
        }
    }
    replies
}

/// Whether `payload` of a remote occupant's message reaches the room: the
/// payloads of the standard extensions a room carries between occupants.
///
/// - XEP-0359 `origin-id`, the identifier the sender's client gave the
///   message. A `stanza-id` is the room's to assign and is not carried.
/// - XEP-0308 `replace` and XEP-0424 `retract`: the room lets an occupant
///   correct or retract only its own archived message.
/// - XEP-0444 `reactions`, XEP-0461 `reply` and the XEP-0428 `fallback`
///   that marks the part of a body standing in for either.
/// - XEP-0333 markers and XEP-0085 chat states.
/// - XEP-0447 `file-sharing`, which is how a client posts an attachment
///   (an empty body and the file's metadata and sources); see
///   [`file_sharing_carried`].
///
/// Everything else is dropped before the room plans the message: this
/// deployment's own payloads (pins, forum actions, framework envelopes),
/// mentions and references, which notify accounts, processing hints, and
/// any payload the room's pipeline has not been reviewed to act on for a
/// remote principal.
fn carried_in_message(payload: &Element) -> bool {
    MESSAGE_EXTENSIONS
        .iter()
        .any(|(ns, names)| payload.ns() == *ns && names.contains(&payload.name()))
        && (payload.ns() != NS_SFS || file_sharing_carried(payload))
}

/// The elements [`carried_in_message`] lets through, by namespace.
const MESSAGE_EXTENSIONS: [(&str, &[&str]); 9] = [
    (waddle_xmpp_core::xep0359::NS_SID, &["origin-id"]),
    (NS_MESSAGE_CORRECT, &["replace"]),
    (NS_MESSAGE_RETRACT, &["retract"]),
    (NS_REACTIONS, &["reactions"]),
    (NS_REPLY, &["reply"]),
    (NS_FALLBACK, &["fallback"]),
    (NS_SFS, &["file-sharing"]),
    (
        NS_CHAT_MARKERS,
        &["markable", "received", "displayed", "acknowledged"],
    ),
    (
        NS_CHATSTATES,
        &["active", "composing", "paused", "inactive", "gone"],
    ),
];

/// The namespaces a room lets through from the asker `evidence` speaks for:
/// those of [`reduced_presence`] and [`reduced_message`].
fn allowed_traffic(evidence: PrincipalEvidence) -> Vec<Feature> {
    let of_co_hosted: &[&str] = if co_hosted(evidence) {
        &[NS_MUJI, NS_WADDLE_IN_CALL, NS_REFERENCE]
    } else {
        &[]
    };
    std::iter::once(NS_CAPS)
        .chain(MESSAGE_EXTENSIONS.iter().map(|(ns, _)| *ns))
        .chain(of_co_hosted.iter().copied())
        .map(Feature::new)
        .collect()
}

/// Whether the account is one of another tenant of this process.
fn co_hosted(evidence: PrincipalEvidence) -> bool {
    matches!(evidence, PrincipalEvidence::Stream(stream) if stream.is_co_hosted())
}

/// The most a remote occupant's `file-sharing` payload may serialise to.
const FILE_SHARING_MAX_BYTES: usize = 8 * 1024;

/// Whether `payload` is a XEP-0447 `file-sharing` a room carries for a
/// remote occupant: file metadata (XEP-0446) is present, it is no larger
/// than [`FILE_SHARING_MAX_BYTES`], and every `url-data` source, plain or
/// inside an encrypted source (XEP-0448), is an `https` URL. The room only
/// relays it: the file stays at the host the sender's own server named.
fn file_sharing_carried(payload: &Element) -> bool {
    if !waddle_xmpp::xep::xep0447::is_file_sharing_element(payload) {
        return false;
    }
    if String::from(payload).len() > FILE_SHARING_MAX_BYTES {
        return false;
    }
    if !payload
        .children()
        .any(waddle_xmpp::xep::xep0446::is_file_metadata_element)
    {
        return false;
    }
    fn https_sources(element: &Element) -> bool {
        element.children().all(|child| {
            let url_ok = child.name() != "url-data"
                || child.attr("target").is_some_and(|target| {
                    target
                        .get(..8)
                        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
                });
            url_ok && https_sources(child)
        })
    }
    https_sources(payload)
}

/// Only authenticated loopback senders can submit personal XEP-0372
/// references. Rebuild them without nested payloads. Room dispatch checks
/// each account against the same snapshot that admits the sender.
fn carry_personal_mentions(source: &Message, reduced: &mut Message) {
    if !has_references(source) || source.bodies.len() != 1 {
        return;
    }
    let references = extract_references_from_message(source);
    let mentions = extract_explicit_mentions(source)
        .map(|m| m.mentions)
        .unwrap_or_default();
    // Dropping a personal notification modifier must never turn a quiet
    // mention into an unconditional ping.
    if mentions
        .iter()
        .any(|m| m.mentions.is_none() && (m.noping || m.active))
        || mentions_exceed_threshold_from_parts(&mentions, &references, DEFAULT_MENTIONS_COUNT)
    {
        return;
    }
    let Some((_, body)) = source.get_best_body(vec![]) else {
        return;
    };
    let length = body.chars().count();
    for reference in references {
        if !reference.is_mention() || reference.anchor.is_some() {
            continue;
        }
        let (Some(begin), Some(end), Some(target)) =
            (reference.begin, reference.end, reference.bare_jid())
        else {
            continue;
        };
        if begin < end
            && end <= length
            && target.node().is_some()
            && reference.uri == xmpp_uri(&target)
        {
            add_reference(reduced, &reference);
        }
    }
}

/// A remote occupant's message as the room sees it: its text, its subject,
/// its thread and the payloads [`carried_in_message`] names, each kind once
/// except `fallback`, which a message may carry for several extensions.
/// `None` when nothing of the message is carried.
fn reduced_message(message: &Message, evidence: PrincipalEvidence) -> Option<Message> {
    let mut reduced = Message::new_with_type(MessageType::Groupchat, message.to.clone());
    reduced.from = message.from.clone();
    reduced.id = message.id.clone();
    reduced.bodies = message.bodies.clone();
    reduced.subjects = message.subjects.clone();
    reduced.thread = message.thread.clone();
    for payload in message.payloads.iter().filter(|p| carried_in_message(p)) {
        let repeated = !payload.is("fallback", NS_FALLBACK)
            && !waddle_xmpp::xep::xep0447::is_file_sharing_element(payload)
            && reduced
                .payloads
                .iter()
                .any(|kept| kept.name() == payload.name() && kept.ns() == payload.ns());
        if !repeated {
            reduced.payloads.push(payload.clone());
        }
    }
    if co_hosted(evidence) {
        carry_personal_mentions(message, &mut reduced);
    }
    let carried =
        !reduced.bodies.is_empty() || !reduced.subjects.is_empty() || !reduced.payloads.is_empty();
    carried.then_some(reduced)
}

/// Whether `replies` hold the room's own available presence for the
/// occupant (status 110): the room seated it.
fn seated(replies: &[Stanza]) -> bool {
    replies.iter().any(|reply| {
        let Stanza::Presence(presence) = reply else {
            return false;
        };
        presence.type_ == PresenceType::None
            && presence
                .payloads
                .iter()
                .filter(|payload| payload.is("x", NS_MUC_USER))
                .flat_map(Element::children)
                .any(|child| {
                    child.is("status", NS_MUC_USER) && child.attr("code") == Some(STATUS_SELF)
                })
    })
}

/// The features of a room or of the MUC service remote askers are told:
/// service discovery, the MUC protocol and the room's XEP-0045 type flags.
/// Anything else stays unadvertised until its use across servers has been
/// demonstrated (ADR-0020 gate G21).
fn told_to_remote(feature: &str) -> bool {
    feature == DISCO_INFO_NS
        || feature == DISCO_ITEMS_NS
        || feature == NS_MUC
        || feature.starts_with("muc_")
}

/// Settle what a session handler's batch carries beside its frames and
/// return the frames as typed stanzas: the answer is handed on to a remote
/// requester, which is all the custody a reply to one has. `None` when a
/// frame is no stanza: an answer read only in part must not be taken for
/// the whole.
pub(crate) async fn settle_answered(
    state: &Arc<WebSocketState>,
    ingress: &crate::ingress::IngressAuthority,
    batch: ResponseBatch,
) -> Option<Vec<Stanza>> {
    let ResponseBatch {
        frames,
        completions,
        mut ingress_reports,
        ..
    } = batch;
    let stanzas: Option<Vec<Stanza>> = frames.into_iter().map(stanza_of).collect();
    for report in &mut ingress_reports {
        let completed = ingress.complete_frame_obligations(report).await;
        if completed.is_err() {
            tracing::warn!("recording a remote principal's answered room request failed");
        }
    }
    for completion in completions {
        let state = Arc::clone(state);
        tokio::spawn(async move {
            // An effect whose completion is not recorded stays leased
            // and is delivered again by the room's outbox.
            let recorded =
                crate::room_effect_outbox::drain::complete_after_write(&state, &completion).await;
            if recorded.is_err() {
                tracing::warn!("recording a remote principal's delivered room effect failed");
            }
        });
    }
    stanzas
}

impl Asked<'_> {
    fn refuse(&self, error: StanzaError) -> RoomReplies {
        RoomReplies::of(refuse(&self.request.stanza, error))
    }

    /// The room the stanza addresses: an address at the MUC service with a
    /// localpart.
    fn room(&self) -> Option<BareJid> {
        self.to.node().map(|_| self.to.to_bare())
    }

    /// Whether accounts at other servers may reach `room` at all
    /// ([`room_open_to_other_servers`]): it exists and is not a group
    /// conversation of this deployment's accounts. `None` when that cannot
    /// be told now.
    async fn open_to_other_servers(&self, room: &BareJid) -> Option<bool> {
        room_open_to_other_servers(self.state, room).await
    }

    /// The refusal of a request for a room accounts at other servers may
    /// not reach, or `None` for a room they may. It is decided before
    /// anything else about the room, the sender's grants and standing
    /// included, so no later answer tells such a room from one that does
    /// not exist. An occupant the room still seats is removed: its seat
    /// was opened while the room was open. While the setting cannot be
    /// read the request is answered with a retryable error and a seat is
    /// left as it is.
    async fn closed_room(&self, room: &BareJid) -> Option<RoomReplies> {
        match self.open_to_other_servers(room).await {
            Some(true) => return None,
            Some(false) => {}
            None => {
                return Some(RoomReplies {
                    stanzas: refuse(&self.request.stanza, internal()),
                    // A seat opened for this request has no room to hold
                    // it; one the occupant already held stays.
                    seat: if self.request.joining {
                        SeatChange::Refused
                    } else {
                        SeatChange::Unchanged
                    },
                });
            }
        }
        let refused = no_such_room();
        if let (Some(seat), false) = (&self.request.seat, self.request.joining) {
            sweep_abandoned_room_occupancy(
                self.state,
                &seat.room,
                &seat.occupant,
                LeaveSessionSelector::Generation(seat.session),
                MucRemovalCause::TechnicalProblem,
            )
            .await;
        }
        Some(RoomReplies {
            stanzas: refuse(&self.request.stanza, refused),
            seat: SeatChange::Refused,
        })
    }

    // --- service discovery and ping ------------------------------------------

    async fn disco_info(&self, iq: &Iq) -> RoomReplies {
        let Iq::Get { payload, .. } = iq else {
            return self.refuse(unavailable());
        };
        // A room's allowed traffic is the one node described to remote
        // askers, to those the room itself is described to.
        let traffic = match payload.attr("node") {
            None => false,
            Some(NODE_MUC_TRAFFIC) if iq.to().is_some_and(|to| to.node().is_some()) => true,
            Some(_) => return self.refuse(no_such_room()),
        };
        let requester = self.request.principal.full();
        let answered = muc_disco_info_for_remote(self.state, iq, requester.as_ref()).await;
        let described = match answered {
            Some(Ok(Iq::Result {
                payload: Some(payload),
                ..
            })) => DiscoInfoResult::try_from(payload).ok(),
            Some(Err(error)) => return self.refuse(error),
            Some(Ok(_)) | None => None,
        };
        // An answer this server could not build is no statement about the
        // address: a peer caches what a service or a room says it is.
        let Some(mut described) = described else {
            return self.refuse(internal());
        };
        if traffic {
            let allowed = DiscoInfoResult {
                node: Some(NODE_MUC_TRAFFIC.to_owned()),
                identities: Vec::new(),
                features: allowed_traffic(self.evidence),
                extensions: Vec::new(),
            };
            return RoomReplies::of(vec![result(iq, Some(Element::from(allowed)))]);
        }
        // Call controls are offered only to accounts of this process.
        let visitor_calls = co_hosted(self.evidence)
            && iq
                .to()
                .and_then(|to| self.state.tenant_of(&to.to_bare()))
                .is_some_and(|owner| visitor_calls::offered_by(self.state, &owner));
        described.features.retain(|feature| {
            told_to_remote(&feature.var)
                || (visitor_calls
                    && matches!(feature.var.as_str(), NS_COMMANDS | NS_CALL_ADMISSION))
        });
        described.extensions.clear();
        RoomReplies::of(vec![result(iq, Some(Element::from(described)))])
    }

    /// XEP-0045 §6.3: the service lists the rooms an account at another
    /// server may reach and be told of ([`muc_rooms_for_remote`]): public,
    /// open to other servers, no group conversation, and, for a room an
    /// enrolled host-grant scope manages, one its grants admit the asker to
    /// view on its stream's evidence. A client without Spaces finds a
    /// Space's rooms here by their plain JIDs. At most
    /// [`MAX_LISTED_ROOMS`] are listed in one answer, paged with XEP-0059.
    /// The listing is answered within [`SERVICE_LISTING_LIMIT`], leaving
    /// out a room that could not be decided in time, and with
    /// `internal-server-error` (type `wait`) when it cannot be built. A
    /// listing that left any room out, for time, for a bound or for grants
    /// that could not be read, tells no count.
    ///
    /// A room's occupants are not listed (§6.5): its answer is an empty
    /// list, the same for every room address, so it tells nothing of the
    /// room.
    async fn disco_items(&self, iq: &Iq) -> RoomReplies {
        let Iq::Get { payload, .. } = iq else {
            return self.refuse(unavailable());
        };
        let Ok(query) = DiscoItemsQuery::try_from(payload.clone()) else {
            return self.refuse(bad_request());
        };
        if query.node.is_some() || self.to.resource().is_some() {
            return self.refuse(no_such_room());
        }
        let listed = if self.to.node().is_some() {
            DiscoItemsResult {
                node: None,
                items: Vec::new(),
                rsm: None,
            }
        } else {
            // The service addressed is some tenant's MUC service, and that
            // tenant's rooms are the ones listed; an address that is no
            // tenant's MUC service lists nothing of any tenant.
            let Some(tenant) = self
                .state
                .tenant_for_domain(self.to.domain().as_str())
                .filter(|tenant| tenant.is_muc(self.to.domain()))
            else {
                return self.refuse(no_such_room());
            };
            let deadline = tokio::time::Instant::now() + SERVICE_LISTING_LIMIT;
            let listed =
                muc_rooms_for_remote(self.state, tenant.services().muc.as_str(), deadline).await;
            let (rooms, omission) = match listed {
                Ok(listed) => listed,
                Err(error) => {
                    tracing::debug!(error = %error, "The MUC service's rooms were not listed");
                    return self.refuse(internal());
                }
            };
            // A listing that left rooms out tells no count (XEP-0059 §1).
            let (items, rsm) = page_listing(
                rooms,
                query.rsm.as_ref(),
                MAX_LISTED_ROOMS,
                omission.complete(),
                |item| item.jid.as_str(),
            );
            DiscoItemsResult {
                node: None,
                items,
                rsm,
            }
        };
        RoomReplies::of(vec![result(iq, Some(Element::from(listed)))])
    }

    /// XEP-0199 ping of the service or a room, and the XEP-0410 self-ping
    /// of the sender's own occupant JID, answered from the room's grants
    /// and then from its occupancy: `not-acceptable` is "not joined".
    async fn ping(&self, iq: &Iq) -> RoomReplies {
        let Some(nick) = self.to.resource() else {
            return RoomReplies::of(vec![result(iq, None)]);
        };
        let not_joined = || {
            self.refuse(error(
                ErrorType::Cancel,
                DefinedCondition::NotAcceptable,
                "You are not joined to this room.",
            ))
        };
        let (Some(seat), Some(occupant)) = (&self.request.seat, self.request.principal.full())
        else {
            return not_joined();
        };
        // An IQ for another occupant would be relayed to an account, which
        // remote senders do not reach (ADR-0020 D7).
        if seat.nick != nick.as_str() {
            return self.refuse(unavailable());
        }
        // What cannot be told now is answered with the one error XEP-0410
        // §4 has a client take no decision from, so that it neither leaves
        // nor enters again on it: any other error means "not joined".
        let undecided = |text: &str| {
            self.refuse(error(
                ErrorType::Wait,
                DefinedCondition::RemoteServerTimeout,
                text,
            ))
        };
        match self.state.deps.app_state.host_grants.room(&seat.room).await {
            RoomGate::Unmanaged => {}
            RoomGate::Unavailable => {
                return undecided("The room's grants could not be read; try again.");
            }
        }
        // A room whose actor cannot be reached now (it is being restored,
        // or its claim is moving) may still seat the occupant; only a room
        // without an actor here seats nobody.
        let actor = match get_room_actor_result(self.state, &seat.room).await {
            Ok(Some(actor)) => actor,
            Ok(None) => return not_joined(),
            Err(_) => return undecided("The room cannot be reached now; try again."),
        };
        let asked = actor
            .ask(PingSelfCheck {
                nick: seat.nick.clone(),
                sender_jid: occupant,
            })
            .reply_timeout(ROOM_ASK_TIMEOUT)
            .await;
        match asked {
            Ok(()) => RoomReplies::of(vec![result(iq, None)]),
            Err(kameo::error::SendError::HandlerError(_)) => not_joined(),
            Err(_) => undecided("The room did not answer; try again."),
        }
    }

    // --- archive --------------------------------------------------------------

    /// A XEP-0313 query of a room's archive, admitted as entry to the room
    /// is (XEP-0313 §5.1.1) for the asker and its stream's evidence, before
    /// the archive is read and again after it.
    async fn archive(&self, iq: &Iq) -> RoomReplies {
        let Some(room) = self.room().filter(|_| self.to.resource().is_none()) else {
            return self.refuse(unavailable());
        };
        let not_found = || self.refuse(no_such_room());
        let Ok(channel) = get_managed_channel_for_room(self.state, &room).await else {
            return self.refuse(internal());
        };
        match resolve_muc_room_archive_access_as(
            self.state,
            &room,
            Some(&self.account),
            &self.evidence,
            channel.as_ref(),
        )
        .await
        {
            RoomArchiveAccess::Allowed => {}
            RoomArchiveAccess::Denied => return self.refuse(forbidden("Operation not permitted.")),
            RoomArchiveAccess::Error => return self.refuse(internal()),
        }
        if is_mam_query_form_request(iq) {
            return RoomReplies::of(vec![Stanza::Iq(Box::new(build_query_form_iq(iq)))]);
        }
        // The room's archive is its own tenant's, as for the tenant's own
        // accounts: never the deployment's.
        let storage = self.state.mam_storage_of(&room);
        if is_mam_metadata_query(iq) {
            let Ok(bounds) = storage
                .archive_bounds(&room, MamArchiveKind::Room, None)
                .await
            else {
                return self.refuse(internal());
            };
            if host_grant_read_still_admitted_as(
                self.state,
                &room,
                Some(&self.account),
                &self.evidence,
            )
            .await
                == Some(false)
            {
                return self.refuse(forbidden("Operation not permitted."));
            }
            return RoomReplies::of(vec![Stanza::Iq(Box::new(build_metadata_iq(
                iq,
                bounds.as_ref(),
            )))]);
        }
        let Ok((query_id, query)) = parse_mam_query(iq) else {
            return self.refuse(error(
                ErrorType::Modify,
                DefinedCondition::BadRequest,
                "Malformed archive query.",
            ));
        };
        let mut page = match storage
            .query_messages(&room, MamArchiveKind::Room, &query)
            .await
        {
            Ok(page) => page,
            Err(MamStorageError::NotFound(_)) => return not_found(),
            Err(_) => return self.refuse(internal()),
        };
        if page.count.is_none() {
            page.count = storage.count_messages(&room).await.ok();
        }
        // A page of a managed room is sent only on a decision taken after
        // it was read, so a revoke that committed before the read keeps it
        // from being sent.
        if host_grant_read_still_admitted_as(self.state, &room, Some(&self.account), &self.evidence)
            .await
            == Some(false)
        {
            return self.refuse(forbidden("Operation not permitted."));
        }
        page.arrange_for_transmission(&query);
        let asker = self.request.principal.address().clone();
        let mut replies: Vec<Stanza> =
            build_result_messages(&query_id, &Jid::from(room), &asker, &page.messages)
                .into_iter()
                .map(Stanza::Message)
                .collect();
        replies.push(Stanza::Iq(Box::new(build_fin_iq(iq, &page))));
        RoomReplies::of(replies)
    }

    // --- presence -------------------------------------------------------------

    async fn presence(&self, presence: &Presence) -> RoomReplies {
        let mut replies = self.decide_presence(presence).await;
        replies.stanzas = with_request_id(replies.stanzas, presence.id.as_deref());
        replies
    }

    async fn decide_presence(&self, presence: &Presence) -> RoomReplies {
        let (Some(room), Some(seat), Some(occupant)) = (
            self.room(),
            self.request.seat.as_ref(),
            self.request.principal.full(),
        ) else {
            // Presence to the service or a room's bare JID, or from an
            // entity that holds no seat and asks for none, is ignored
            // (XEP-0045 §17.3).
            return RoomReplies::none();
        };
        let reduced = match reduced_presence(presence, self.evidence) {
            Ok(reduced) => reduced,
            Err(error) => return self.refuse_presence(&room, *error),
        };
        match presence.type_ {
            PresenceType::None => self.enter_or_update(&room, seat, &occupant, &reduced).await,
            PresenceType::Unavailable if !self.request.joining => {
                let frames =
                    handle_muc_leave(self.state, &room, &occupant, &seat.nick, seat.session, None)
                        .await;
                // The room no longer seats the occupant, whatever of its
                // answer could be read: the seat is given up.
                match stanzas_of(frames) {
                    Some(stanzas) => RoomReplies::of(stanzas),
                    None => RoomReplies {
                        stanzas: Vec::new(),
                        seat: SeatChange::Refused,
                    },
                }
            }
            _ => RoomReplies::none(),
        }
    }

    /// Refuse a presence the room cannot take, naming the operation it was
    /// (RFC 6120 §8.3.4), as the room's own handlers do.
    fn refuse_presence(&self, room: &BareJid, mut error: StanzaError) -> RoomReplies {
        let operation = if self.request.joining {
            MucPresenceErrorKind::Join
        } else {
            MucPresenceErrorKind::Update
        };
        error.by = Some(Jid::from(room.clone()));
        error.other = Some(operation.into());
        self.refuse(error)
    }

    /// Available presence to an occupant JID: a change of availability or
    /// nickname by an occupant the room seats, and otherwise a join
    /// (XEP-0045 §7.2), seated under the seat's occupancy generation.
    async fn enter_or_update(
        &self,
        room: &BareJid,
        seat: &Seat,
        occupant: &FullJid,
        presence: &Presence,
    ) -> RoomReplies {
        let Some(nick) = self.to.resource().map(|nick| nick.as_str().to_owned()) else {
            return RoomReplies::none();
        };
        if !self.request.joining {
            let updated = try_handle_muc_presence_update(
                self.state,
                room,
                occupant,
                &nick,
                seat.session,
                presence,
                PresenceNickAuthority::Remote,
            )
            .await;
            if let Some(frames) = updated {
                return RoomReplies::of(stanzas_of(frames).unwrap_or_default());
            }
            // The presence enters the room: the room does not seat the
            // occupant any more, or the occupant asks to enter again. It
            // is decided as a join, on a seat opened for it, so that the
            // room's answer precedes its traffic for the occupant
            // (XEP-0045 §7.1); the router asks again with that seat.
            return RoomReplies {
                stanzas: Vec::new(),
                seat: SeatChange::Rejoin,
            };
        }
        // The join handler reads the joiner's address from a session. This
        // one names the remote account and nothing else: it is no
        // credential, is stored nowhere, and every decision the join takes
        // for the joiner names the stream's evidence.
        let localpart = self
            .account
            .node()
            .map_or_else(|| self.account.to_string(), |node| node.to_string());
        let address = Session::new(self.account.as_str(), &localpart, &localpart);
        // The room's own tenant decides what the joiner is to it.
        let Some(room_tenant) = self.state.tenant_of(room) else {
            return self.refuse(no_such_room());
        };
        let frames = handle_muc_join_with_ordered_relay(
            self.state,
            MucJoinRequest {
                domain: room_tenant.domain(),
                room_jid: room,
                sender_jid: occupant,
                nick: &nick,
                presence_show: presence
                    .show
                    .clone()
                    .map(NotificationPresenceShow::from_xep0045),
                occupancy_session: seat.session,
                authenticated_session: Some(&address),
                registry_owner: None,
                // A join for a room another replica holds was carried
                // there with its stream's evidence before it reached this
                // host; the session relay, which names its requester
                // without one, is never taken for a remote principal.
                ordered_relay_origin: None,
                evidence: self.evidence,
                // A join the router stops waiting for after its per-item
                // budget still finishes the notices it started.
                owned_state: Some(self.state),
                password: waddle_xmpp::muc::join_presence_password(presence),
            },
        )
        .await;
        let Some(stanzas) = stanzas_of(frames) else {
            // The room may have seated the occupant, and its answer cannot
            // be given: the occupant is removed again rather than left
            // seated without having been told.
            tracing::warn!("a room's answer to a remote occupant's join could not be read");
            sweep_abandoned_room_occupancy(
                self.state,
                room,
                occupant,
                LeaveSessionSelector::Generation(seat.session),
                MucRemovalCause::TechnicalProblem,
            )
            .await;
            return RoomReplies {
                stanzas: refuse(&self.request.stanza, internal()),
                seat: SeatChange::Refused,
            };
        };
        let seat = if seated(&stanzas) {
            SeatChange::Seated
        } else {
            SeatChange::Refused
        };
        RoomReplies { stanzas, seat }
    }

    /// Whether a subject change of the sender may be put to `room`: the
    /// room lets every occupant change its subject, or the sender's
    /// privileged standing is honoured on the stream that carried the
    /// request (ADR-0020 D8). `None` when that cannot be told now: the
    /// room's actor cannot be reached or its configuration read. A room
    /// that cannot say is asked nothing.
    async fn may_ask_subject_change(&self, room: &BareJid) -> Option<bool> {
        let actor = match get_room_actor_result(self.state, room).await {
            Ok(Some(actor)) => actor,
            Ok(None) => return Some(false),
            Err(_) => return None,
        };
        let affiliation = actor
            .ask(GetAffiliation {
                jid: self.account.clone(),
            })
            .reply_timeout(ROOM_ASK_TIMEOUT)
            .await
            .ok()?;
        if privilege_counts(self.state, room, &self.account, &self.evidence, affiliation).await {
            return Some(true);
        }
        actor
            .ask(GetConfig)
            .reply_timeout(ROOM_ASK_TIMEOUT)
            .await
            .ok()
            .map(|config| config.occupants_may_change_subject)
    }

    // --- administration -------------------------------------------------------

    /// XEP-0045 `muc#admin`: the affiliation and role lists of a room and
    /// changes to them. The requester is decided on its stream's evidence
    /// by the handler a session's request reaches: in a room an enrolled
    /// scope manages from its canonical grants, with an affiliation change
    /// recorded through the store on that evidence and behind the
    /// revocation fence; in any other room from the standing the room
    /// holds for it, honoured as D8 says.
    async fn admin(&self, iq: &Iq) -> RoomReplies {
        let Some(requester) = self.request.principal.full() else {
            return self.refuse(forbidden("Operation not permitted."));
        };
        self.take_if_change(iq);
        let Some(batch) = muc_admin_for_remote(self.state, iq, &requester, &self.evidence).await
        else {
            return self.refuse(no_such_room());
        };
        self.answered(batch).await
    }

    /// XEP-0045 `muc#owner` (configuration and destruction) and XEP-0425
    /// moderation, decided as [`Self::admin`] is.
    async fn owner_or_moderation(&self, iq: &Iq) -> RoomReplies {
        let Some(requester) = self.request.principal.full() else {
            return self.refuse(forbidden("Operation not permitted."));
        };
        self.take_if_change(iq);
        let Some(batch) =
            muc_owner_or_moderation_for_remote(self.state, iq, &requester, &self.evidence).await
        else {
            return self.refuse(no_such_room());
        };
        // The handler answers nothing to a moderation element that is no
        // request to retract a message; an IQ request is always answered
        // (RFC 6120 §8.2.3). An owner's destruction may answer nothing
        // here: its completion is then delivered by the room's outbox.
        if self.request.operation == RoomOperation::Moderation
            && batch.frames.is_empty()
            && batch.completions.is_empty()
        {
            return self.refuse(error(
                ErrorType::Modify,
                DefinedCondition::BadRequest,
                "Malformed moderation request.",
            ));
        }
        self.answered(batch).await
    }

    /// Mark the request taken ([`crate::s2s::route::Taken`]) when `iq` asks
    /// for a change, which the handler may apply before it answers; a
    /// request that only reads is never taken.
    fn take_if_change(&self, iq: &Iq) {
        if matches!(iq, Iq::Set { .. }) {
            self.request.taken.take();
        }
    }

    /// The answer of a handler written for sessions, for the remote
    /// requester. A session's connection settles what the batch carries
    /// beside its frames once its writer has taken them; here the answer is
    /// handed to the router's queue for the sender's domain, which is all
    /// the custody a reply to a remote sender has, so they are settled as
    /// the answer is returned. A room effect's completion can wait for
    /// other occupants' connections to take their copies, so it is settled
    /// off the room's request order.
    async fn answered(&self, batch: ResponseBatch) -> RoomReplies {
        // The tenant of the room or service asked holds its obligations.
        let ingress = self.state.ingress_of(&self.to.to_bare());
        match settle_answered(self.state, &ingress, batch).await {
            Some(stanzas) => RoomReplies::of(stanzas),
            // The request may have been applied, and its answer cannot be
            // given in full.
            None => self.refuse(internal()),
        }
    }

    // --- messages -------------------------------------------------------------

    /// XEP-0045 §7.13 and §8.6: a seated remote occupant asks for voice, or
    /// a remote moderator answers an approval form, as a session of this
    /// deployment would. The room decides on the standing it holds for the
    /// sender, honoured for the stream that carried the form.
    async fn voice_form(&self, message: &Message, form: VoiceForm) -> RoomReplies {
        let Some(room) = self.room() else {
            return RoomReplies::none();
        };
        let Some(sender) = self
            .request
            .principal
            .full()
            .filter(|_| self.request.seat.is_some())
        else {
            // XEP-0045 §7.4: only an occupant sends to the room.
            return self.refuse(error(
                ErrorType::Modify,
                DefinedCondition::NotAcceptable,
                "You are not an occupant of this room.",
            ));
        };
        if matches!(form, VoiceForm::Approval { allow: true, .. }) {
            // The room may apply the role change before it answers.
            self.request.taken.take();
        }
        let mut stamped = message.clone();
        stamped.from = Some(Jid::from(sender.clone()));
        let deps = build_interpret_deps(self.state, None);
        let voice_sender = VoiceSender {
            jid: &sender,
            evidence: &self.evidence,
        };
        let Some(room_tenant) = self.state.tenant_of(&room) else {
            return self.refuse(no_such_room());
        };
        let decision = decide_voice_form(
            &stamped,
            self.state,
            &deps,
            &voice_sender,
            &room,
            form,
            room_tenant.services().muc.as_str(),
        )
        .await;
        match decision {
            VoiceDecision::NotHere => self.refuse(no_such_room()),
            VoiceDecision::Answered(batch) => self.answered(batch).await,
        }
    }

    async fn message(&self, message: &Message) -> RoomReplies {
        if message.type_ == MessageType::Error {
            return RoomReplies::none();
        }
        // A headline, or a message that carries only a chat state or a
        // marker, is never answered with an error: what is not taken of
        // it is dropped.
        let unanswered = crate::s2s::route::is_unanswered_message(message);
        if message.type_ == MessageType::Normal && self.to.resource().is_none() {
            match parse_voice_form(message) {
                Ok(Some(form)) => return self.voice_form(message, form).await,
                Err(_) => return self.refuse(bad_request()),
                Ok(None) => {}
            }
        }
        let room = match (message.type_.clone(), self.room(), self.to.resource()) {
            (MessageType::Groupchat, Some(room), None) => room,
            _ if unanswered => return RoomReplies::none(),
            // Private messages, invitations and declines.
            _ => {
                return self.refuse(error(
                    ErrorType::Cancel,
                    DefinedCondition::FeatureNotImplemented,
                    "Only messages to the room are accepted from occupants of other servers.",
                ));
            }
        };
        let Some(occupant) = self
            .request
            .principal
            .full()
            .filter(|_| self.request.seat.is_some())
        else {
            if unanswered {
                return RoomReplies::none();
            }
            // XEP-0045 §7.4: only an occupant sends to the room.
            return self.refuse(error(
                ErrorType::Modify,
                DefinedCondition::NotAcceptable,
                "You are not an occupant of this room.",
            ));
        };
        let Some(mut message) = reduced_message(message, self.evidence) else {
            // Nothing a room carries between occupants: not relayed and
            // not answered.
            return RoomReplies::none();
        };
        // XEP-0045 §8.1: a room lets its moderators change the subject,
        // and its other occupants when its configuration says so. A
        // moderator's standing counts for a remote occupant only as D8
        // honours it for the stream that carried this request; the room
        // then applies its own check to the occupant's role.
        if waddle_xmpp::muc::is_groupchat_subject_change_message(&message) {
            match self.may_ask_subject_change(&room).await {
                Some(true) => {}
                Some(false) => {
                    return self.refuse(forbidden(
                        "Occupants from other servers may change the subject only where the \
                         room lets every occupant, or as a moderator over a \
                         certificate-authenticated stream from a trusted server.",
                    ));
                }
                // Whether the room lets it cannot be told now: the sender
                // may try again, and is not told that it may not.
                None => return self.refuse(internal()),
            }
        }
        // What an admitted domain can make this deployment store is
        // bounded for each of its accounts as well as for the domain. A
        // message of a kind the room archives is counted when it is put to
        // the room, whether or not the room then accepts it.
        let room_tenant = {
            let lower = room.domain().as_str().to_ascii_lowercase();
            let candidate = lower.strip_prefix("muc.").unwrap_or(&lower);
            waddle_broker_core::identity::TenantId::parse(candidate)
                .or_else(|_| waddle_broker_core::identity::TenantId::parse(&lower))
                .unwrap_or_else(|_| {
                    waddle_broker_core::identity::TenantId::parse("localhost")
                        .expect("static fallback tenant id")
                })
        };
        if is_archivable(&message) && !self.archive_writes.take(&room_tenant, &self.account) {
            archive_write_limited();
            return self.refuse(error(
                ErrorType::Wait,
                DefinedCondition::ResourceConstraint,
                "Too many messages; try again later.",
            ));
        }
        message.from = Some(Jid::from(occupant.clone()));
        message.to = Some(Jid::from(room.clone()));
        let target = NormalizedTarget::Bare(room.clone());
        let Ok(digest_input) = crate::ingress::submission::digest_input(
            &message,
            &DigestContext {
                target: target.clone(),
                // The room is the only authority of this deployment that
                // stamps the message; the sender's own archive is its
                // server's.
                server_authorities: vec![room.clone()],
                stanza_lang: None,
            },
        ) else {
            return self.refuse(error(
                ErrorType::Modify,
                DefinedCondition::BadRequest,
                "The message cannot be accepted as sent.",
            ));
        };
        let deps = build_interpret_deps(self.state, None);
        let plan = plan_remote_occupant_groupchat(&deps, room.clone(), message).await;
        // A request for a room another replica holds was carried there
        // before it reached this host; the room's claim moved since.
        if matches!(plan.room_execution, RoomExecutionPath::Remote { .. }) {
            return self.refuse(error(
                ErrorType::Wait,
                DefinedCondition::ResourceConstraint,
                "This room is moving between server nodes; try again later.",
            ));
        }
        let submission = IngressSubmission {
            identity: IngressStreamIdentity::Remote {
                account: self.account.clone(),
                target: RemoteIngressTarget::Room,
            },
            principal: IngressPrincipal::Remote(RemoteOccupantPrincipal {
                account: self.account.clone(),
                evidence: StreamEvidence::of(&self.request.principal),
            }),
            sender: occupant,
            target,
            plan,
            digest_input,
            connection_generation: TransportGeneration::Host,
        };
        let authority = self.state.ingress_of(&room);
        // From here the room may accept the message: one the router gives
        // up on is no longer answered with an error.
        self.request.taken.take();
        let decision = authority.commit(&submission).await;
        if !decision.class.advances() {
            return self.refuse(internal());
        }
        // The acceptance is committed: its effects run within their own
        // budget, and an effect that does not finish is recovered by the
        // ingress authority, not answered here.
        let executed = authority.execute(&decision, &ImmediateSink, &deps);
        let Ok(mut report) = tokio::time::timeout(MESSAGE_EFFECTS_TIMEOUT, executed).await else {
            return RoomReplies::none();
        };
        let stanzas = report
            .frame_obligations
            .iter()
            .flat_map(|obligation| obligation.frames.iter())
            .map(|frame| frame.stanza.clone())
            .collect();
        // The answer is handed to the router's queue for the sender's
        // domain, which is all the custody a reply to a remote sender has.
        if authority
            .complete_frame_obligations(&mut report)
            .await
            .is_err()
        {
            tracing::warn!("recording a remote occupant's answered room message failed");
        }
        RoomReplies::of(stanzas)
    }
}

#[async_trait]
impl LocalRooms for WebSocketLocalRooms {
    async fn handle(&self, request: RoomRequest) -> RoomReplies {
        let Some(state) = self.state.upgrade() else {
            return RoomReplies::none();
        };
        let to = match &request.stanza {
            Stanza::Iq(iq) => iq.to().cloned(),
            Stanza::Message(message) => message.to.clone(),
            Stanza::Presence(presence) => presence.to.clone(),
        };
        let Some(to) = to else {
            return RoomReplies::none();
        };
        let asked = Asked {
            state: &state,
            archive_writes: &self.archive_writes,
            request: &request,
            to: &to,
            account: request.principal.account().as_bare_jid().clone(),
            evidence: PrincipalEvidence::of(&request.principal),
        };
        // The D1 decision where the effect happens: a domain the snapshot
        // this replica runs does not admit, or a stream below host policy's
        // strength, is refused whatever the room holds for the account.
        // A service no tenant of this process runs holds no room: it answers
        // as for a room that does not exist (XEP-0045 §7.4), whoever asks.
        if state.tenant_of(&to.to_bare()).is_none() {
            return RoomReplies {
                stanzas: refuse(&request.stanza, no_such_room()),
                seat: SeatChange::Refused,
            };
        }
        let admitted = principal_witness(&state, &to.to_bare(), &asked.account, &asked.evidence)
            .is_some_and(|witness| witness.grants_honoured());
        if !admitted {
            return RoomReplies {
                stanzas: refuse(
                    &request.stanza,
                    forbidden("This service does not admit your server."),
                ),
                seat: SeatChange::Refused,
            };
        }
        // A room that is not open to other servers answers every request
        // that could tell it from a room that does not exist the same way.
        // A ping of a room's bare JID and a `disco#items` request are
        // answered alike for every address, presence from a sender without
        // a seat that asks for none is ignored, and a message from such a
        // sender is refused before its room is looked at, so those say
        // nothing about the room either.
        let names_room = match request.operation {
            RoomOperation::DiscoInfo
            | RoomOperation::Admin
            | RoomOperation::Owner
            | RoomOperation::Moderation => true,
            // A query addressed to an occupant JID is refused the same way
            // whatever its room is.
            RoomOperation::Archive => to.resource().is_none(),
            RoomOperation::Presence | RoomOperation::Message => request.seat.is_some(),
            RoomOperation::DiscoItems | RoomOperation::Ping => false,
        };
        if let Some(room) = asked.room().filter(|_| names_room) {
            if let Some(refused) = asked.closed_room(&room).await {
                return refused;
            }
        }
        match (request.operation, &request.stanza) {
            (RoomOperation::DiscoInfo, Stanza::Iq(iq)) => asked.disco_info(iq).await,
            (RoomOperation::DiscoItems, Stanza::Iq(iq)) => asked.disco_items(iq).await,
            (RoomOperation::Ping, Stanza::Iq(iq)) => asked.ping(iq).await,
            (RoomOperation::Archive, Stanza::Iq(iq)) => asked.archive(iq).await,
            (RoomOperation::Presence, Stanza::Presence(presence)) => asked.presence(presence).await,
            (RoomOperation::Message, Stanza::Message(message)) => asked.message(message).await,
            (RoomOperation::Admin, Stanza::Iq(iq)) => asked.admin(iq).await,
            (RoomOperation::Owner | RoomOperation::Moderation, Stanza::Iq(iq)) => {
                asked.owner_or_moderation(iq).await
            }
            _ => asked.refuse(unavailable()),
        }
    }

    async fn place(&self, principal: &RemotePrincipal, stanza: &Stanza) -> RoomPlacement {
        let Some(carrier) = &self.carrier else {
            return RoomPlacement::Here;
        };
        let to = match stanza {
            Stanza::Iq(iq) => iq.to(),
            Stanza::Message(message) => message.to.as_ref(),
            Stanza::Presence(presence) => presence.to.as_ref(),
        };
        // The service itself is every replica's.
        match to.filter(|to| to.node().is_some()) {
            Some(to) => carrier.place(&to.to_bare(), principal, stanza).await,
            None => RoomPlacement::Here,
        }
    }

    async fn unseat(&self, seat: &Seat, end: SeatEnd) -> bool {
        tracing::debug!(?end, "removing a remote occupant whose seat ended");
        // Whether the room seats this occupancy now: only then is it this
        // call's to remove. A room that cannot say is asked to remove it
        // all the same, without that being taken for a removal.
        let seated = self.seats(seat).await;
        if seated == Some(false) {
            return false;
        }
        self.remove_unseated(&seat.room, &seat.occupant, seat.session)
            .await;
        seated == Some(true)
    }

    async fn remove_unseated(
        &self,
        room: &BareJid,
        occupant: &FullJid,
        session: waddle_xmpp_core::OccupancySessionGeneration,
    ) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        // The removal is pinned to the occupancy generation, so a later
        // join of the same full JID keeps its seat. Those who stay are
        // told with status 333 (XEP-0045 §11.1); the removed occupant's
        // own copy finds no seat and is not sent.
        sweep_abandoned_room_occupancy(
            &state,
            room,
            occupant,
            LeaveSessionSelector::Generation(session),
            MucRemovalCause::TechnicalProblem,
        )
        .await;
    }

    async fn seats(&self, seat: &Seat) -> Option<bool> {
        let state = self.state.upgrade()?;
        // A room whose actor cannot be reached now (it is being restored,
        // or its claim is moving) may seat the occupant: only a room this
        // replica holds no actor for seats nobody.
        let Some(actor) = get_room_actor_result(&state, &seat.room).await.ok()? else {
            return Some(false);
        };
        let seated = actor
            .ask(GetOccupantSessionGeneration {
                jid: seat.occupant.clone(),
            })
            .reply_timeout(ROOM_ASK_TIMEOUT)
            .await
            .ok()?;
        Some(seated == Some(seat.session))
    }

    fn carries(&self) -> bool {
        self.carrier.is_some()
    }

    async fn occupancies(
        &self,
        room: &BareJid,
    ) -> Option<Vec<(FullJid, waddle_xmpp_core::OccupancySessionGeneration)>> {
        let state = self.state.upgrade()?;
        // A room without an actor here seats nobody here; one whose actor
        // cannot be reached now is not answered for.
        let Some(actor) = get_room_actor_result(&state, room).await.ok()? else {
            return Some(Vec::new());
        };
        actor
            .ask(GetSeatedSessionGenerations)
            .reply_timeout(ROOM_ASK_TIMEOUT)
            .await
            .ok()
    }
}

/// How a room of this deployment appears to accounts at other servers,
/// under XEP-0045 alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoteRoomView {
    /// No room, or a group conversation of this deployment's accounts:
    /// answered as one that does not exist.
    Absent,
    /// A room that is not public (`muc#roomconfig_publicroom` off): it is
    /// not listed, but may be addressed and joined subject to its own
    /// admission.
    Hidden,
    /// A public room: listed in `disco#items`, and joined subject to its
    /// own admission.
    Listed,
}

impl RemoteRoomView {
    fn of(public_room: bool, group_dm: bool) -> Self {
        match (group_dm, public_room) {
            (true, _) => Self::Absent,
            (false, false) => Self::Hidden,
            (false, true) => Self::Listed,
        }
    }
}

/// How `room` appears to accounts at other servers ([`RemoteRoomView`]),
/// as the room host decides it for every request and as a Space decides
/// whether to tell a remote principal of the room. `None` when that cannot
/// be told now.
///
/// It is read from the room's actor when this replica holds one, and
/// otherwise from the channel catalog, which a room's configuration keeps
/// in step. A room with neither is absent: no room is created for a remote
/// principal. A room whose actor cannot be reached now (it is being
/// restored, or its claim is moving) is "cannot be told" unless its
/// catalog row names a group conversation, so the retryable answer never
/// tells a group conversation from an address with no room.
pub(crate) async fn remote_room_view(
    state: &WebSocketState,
    room: &BareJid,
) -> Option<RemoteRoomView> {
    if !is_muc_room_jid(state, room).await {
        return Some(RemoteRoomView::Absent);
    }
    let read_catalog = || async {
        let channel = get_managed_channel_for_room(state, room).await.ok()?;
        // `None` for an address without a row.
        Some(channel.map(|channel| {
            RemoteRoomView::of(
                channel.public_room,
                channel.channel_type == waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM,
            )
        }))
    };
    match get_room_actor_result(state, room).await {
        Ok(Some(actor)) => {
            let config = actor
                .ask(GetConfig)
                .reply_timeout(ROOM_ASK_TIMEOUT)
                .await
                .ok()?;
            Some(RemoteRoomView::of(config.public_room, config.group_dm))
        }
        Ok(None) => Some(read_catalog().await?.unwrap_or(RemoteRoomView::Absent)),
        Err(_) => match read_catalog().await? {
            Some(RemoteRoomView::Absent) => Some(RemoteRoomView::Absent),
            _ => None,
        },
    }
}

/// Whether accounts at other servers may reach `room` at all: it exists
/// and is not a group conversation of this deployment's accounts
/// ([`remote_room_view`]). `None` when that cannot be told now.
pub(crate) async fn room_open_to_other_servers(
    state: &WebSocketState,
    room: &BareJid,
) -> Option<bool> {
    remote_room_view(state, room)
        .await
        .map(|view| view != RemoteRoomView::Absent)
}

/// Whether `room` is listed to accounts at other servers, as a child of a
/// Space or in `disco#items`: it is public and no group conversation
/// ([`remote_room_view`]). `None` when that cannot be told now.
pub(crate) async fn room_listed_to_other_servers(
    state: &WebSocketState,
    room: &BareJid,
) -> Option<bool> {
    remote_room_view(state, room)
        .await
        .map(|view| view == RemoteRoomView::Listed)
}
