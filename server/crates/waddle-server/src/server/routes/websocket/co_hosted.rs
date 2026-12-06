//! The other tenants this server process hosts, as the accounts of a tenant
//! reach them (ADR-0020 D10 and D8 at the effect boundary; ADR-0021 tenant
//! isolation; XEP-0030, XEP-0045, XEP-0060 and XEP-0503).
//!
//! One process may host several tenants, each its own XMPP domain with its
//! own services (`rawkode.chat` with `muc.rawkode.chat` and
//! `spaces.rawkode.chat`, `waddle.social` with its own). An account of one
//! tenant is never an account of another: to every other tenant it is a
//! remote principal, exactly as an account of an independent server reached
//! over S2S would be, and the other tenants are remote servers to it. S2S
//! runs in open admission mode, so a tenant needs no list of peers to reach
//! another, and gets the answers a remote peer gets.
//!
//! When `rawkode@rawkode.chat/web` addresses the server domain, the Spaces
//! service or the MUC service of `waddle.social`, the stanza crosses the
//! tenant boundary through the S2S router's own reachability decision
//! ([`reach`]) and the same handlers that serve a stanza arriving on an
//! inbound S2S stream:
//!
//! - the server domain answers its XEP-0030 discovery and XEP-0199 ping as
//!   it answers a remote entity ([`server_answers`]), listing the MUC and
//!   Spaces services beside it;
//! - the Spaces service is [`WebSocketLocalSpaces`]: which Spaces it lists,
//!   and their rooms, are decided for the principal as for a remote one;
//! - the MUC service is [`WebSocketLocalRooms`]: rooms follow XEP-0045 as
//!   for any remote principal, so a public room is listed, any room but a
//!   group conversation may be joined subject to its own admission
//!   (members-only, password, bans), and a group conversation answers as a
//!   room that does not exist;
//! - every other service (upload, push, community, extensions, calls) is
//!   refused as it is to a remote principal, with `service-unavailable`, and
//!   so is any request of the server domain beyond discovery and ping;
//! - an account of the other tenant, its bare or full JID, is not reached:
//!   an address there is answered as a domain with no route.
//!
//! The sender is a [`RemotePrincipal`] of its own home, with
//! [`StreamEvidence::co_hosted`] evidence: no stream carried it, because
//! this process authenticated the account itself. The receiving tenant
//! admits its home as it admits a remote home in open admission mode
//! (`PrincipalPolicy::with_co_hosted`), never as a trusted home: its bans
//! and member-level grants are honoured, privileged standing and room
//! moderation are not. A remote principal creates no room, and only the
//! reviewed operations reach a room, each stanza rebuilt from an allowlist
//! of payloads.
//!
//! What a tenant learns of the guest is what any server learns of a remote
//! principal: its full JID, its reduced presence and the messages it sends
//! to a room. No account, session, roster, inbox, archive, upload or
//! credential of the guest's tenant is read for the request, and the guest's
//! session reads nothing of the other tenant but the answers a remote peer
//! gets. The guest's own home keeps delivering to its resource: the room's
//! traffic for the occupant reaches the resource's connection on this
//! process as a remote room's traffic reaches a resource through its home.
//!
//! The occupant's seat is its connection's occupancy generation, which the
//! room seats it under; leaving, a lost connection and a superseded session
//! are handled by the connection's own cleanup, which leaves every room of
//! the process that seats the full JID under that generation.
//!
//! Every tenant hosts guests of every other tenant, the default tenant
//! included, with its own rooms, Spaces, stores and grants deciding: the
//! room and the Spaces host resolve the tenant from the address a request
//! names and decide under that tenant's account domain
//! (`principal_witness`). Limits: a room another replica holds is not
//! reached (the room host carries no request between replicas for this
//! path).
//!
//! A guest's Space subscription is notified on this process, not through
//! the S2S router, which never routes to a domain this process serves: the
//! PubSub fan-out delivers the event to the guest's bound resources, after
//! deciding it as for a subscriber at another server
//! ([`super::s2s_spaces::CoHostedAudience`]).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use jid::{BareJid, DomainRef, FullJid, Jid};
use waddle_xmpp::muc::room_actor::GetOccupantSessionGeneration;
use waddle_xmpp::Stanza;
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::presence::Type as PresenceType;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

use super::cleanup::get_room_actor_result;
use super::s2s_accounts;
use super::s2s_rooms::{refuse, WebSocketLocalRooms};
use super::s2s_spaces::WebSocketLocalSpaces;
use super::WebSocketState;
use crate::destination::{Destination, ServedDomains, ServedService};
use crate::permissions::host_grant::StreamEvidence;
use crate::s2s::conn::AuthenticationStrength;
use crate::s2s::route::{
    reach, server_answers, InboundReach, LocalRooms, LocalSpaces, LocalTarget, ProfileRequest,
    Reachable, RemotePrincipal, RoomOperation, RoomRequest, Seat, SeatChange, SpaceOperation,
    SpaceReply, SpaceRequest, Taken, MAX_SPACE_REPLIES,
};

/// Longest the room host takes for one request of a co-hosted occupant,
/// as the S2S router allows for one of a remote occupant.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest the room actor takes to say whether it seats the sender.
const SEAT_ASK_TIMEOUT: Duration = Duration::from_secs(2);

/// The hosts the accounts of the other tenants reach this process's
/// services through. They are attached once the WebSocket state exists,
/// since each holds that state weakly.
#[derive(Default)]
pub(crate) struct CoHosted {
    rooms: OnceLock<Arc<WebSocketLocalRooms>>,
    spaces: OnceLock<Arc<WebSocketLocalSpaces>>,
}

impl CoHosted {
    /// Host the rooms and Spaces of `state` for the accounts of the other
    /// tenants. Only the first attachment counts.
    pub(crate) fn attach(state: &Arc<WebSocketState>) {
        let _ = state
            .co_hosted
            .rooms
            .set(Arc::new(WebSocketLocalRooms::new(state, None)));
        let _ = state
            .co_hosted
            .spaces
            .set(Arc::new(WebSocketLocalSpaces::without_notifications(state)));
    }

    fn reachable(&self) -> Reachable {
        Reachable {
            rooms: self.rooms.get().is_some(),
            spaces: self.spaces.get().is_some(),
        }
    }
}

/// What the address a bound resource sent a stanza to is, when it is at a
/// domain of another tenant of this process.
pub(crate) struct CoHostedTarget {
    /// The domains of the other tenant, as a remote peer would find them.
    served: ServedDomains,
    /// The entity at them the address names.
    local: LocalTarget,
}

/// Whether `to` is at the server domain or a service of a tenant of this
/// process other than the tenant of `sender`. `None` for every other
/// address: the sender's own tenant's, an account of another tenant (which
/// no remote principal reaches in-process either), an unserved domain, and
/// every address on a server that hosts one tenant.
pub(crate) fn co_hosted_target(
    state: &WebSocketState,
    sender: &FullJid,
    to: Option<&Jid>,
) -> Option<CoHostedTarget> {
    let to = to?;
    let other = state.tenant_for_domain(to.domain().as_str())?;
    let home = state.tenant_for_domain(sender.domain().as_str())?;
    if other.tenant_id() == home.tenant_id() {
        return None;
    }
    let served = other.served_domains()?;
    let destination = served.classify(Some(to));
    if matches!(
        destination,
        Destination::LocalBare(_) | Destination::LocalFull(_)
    ) {
        return None;
    }
    Some(CoHostedTarget {
        served: served.clone(),
        local: LocalTarget::of(&destination)?,
    })
}

/// A profile read of an account of another tenant of this process: an IQ
/// `get` to its bare JID that is exactly one of the reviewed shapes of
/// [`ProfileRequest`] (the XEP-0054 vCard, the XEP-0292 vCard4 node, the
/// XEP-0172 nickname node). Answering these is what lets a person see the
/// photo and name of someone at a neighbouring tenant; nothing else of an
/// account is reached (an address there is otherwise a domain with no
/// route).
pub(crate) fn profile_read_of(
    state: &WebSocketState,
    sender: &FullJid,
    iq: &Iq,
) -> Option<(BareJid, ProfileRequest)> {
    let to = iq.to()?;
    to.resource().is_none().then_some(())?;
    to.node()?;
    let other = state.tenant_for_domain(to.domain().as_str())?;
    let home = state.tenant_for_domain(sender.domain().as_str())?;
    if other.tenant_id() == home.tenant_id() {
        return None;
    }
    let stanza = Stanza::Iq(Box::new(iq.clone()));
    match reach(LocalTarget::AccountBare, &stanza, Reachable::default()) {
        InboundReach::AccountRequest(request) => Some((to.to_bare(), request)),
        _ => None,
    }
}

/// Answer `iq`, a profile read ([`profile_read_of`]) from `sender`, as the
/// account's tenant answers a remote server: decided for `sender` as a
/// co-hosted principal, `service-unavailable` for a nonexistent, retired or
/// blocking account.
pub(crate) async fn answer_profile_read(
    state: &WebSocketState,
    sender: &FullJid,
    iq: Iq,
    account: BareJid,
    request: ProfileRequest,
) -> Vec<Stanza> {
    let stanza = Stanza::Iq(Box::new(iq.clone()));
    let Ok(principal) = RemotePrincipal::co_hosted(sender) else {
        return refuse(&stanza, unavailable());
    };
    let answered = tokio::time::timeout(
        REQUEST_TIMEOUT,
        s2s_accounts::answer_profile_read(
            state,
            &principal,
            &account,
            from_sender_iq(iq, sender),
            request,
        ),
    )
    .await;
    match answered {
        Ok(Some(reply)) => vec![Stanza::Iq(Box::new(reply))],
        Ok(None) => refuse(&stanza, unavailable()),
        Err(_) => {
            tracing::warn!("a co-hosted profile read timed out");
            refuse(&stanza, internal())
        }
    }
}

fn from_sender_iq(iq: Iq, sender: &FullJid) -> Iq {
    match from_sender(Stanza::Iq(Box::new(iq)), sender) {
        Stanza::Iq(iq) => *iq,
        _ => unreachable!("from_sender keeps the stanza kind"),
    }
}

/// Whether the accounts at `domain` reach other tenants of this process,
/// which they do as they reach remote servers: the process hosts more than
/// one tenant.
pub(crate) fn federates(state: &WebSocketState, domain: &str) -> bool {
    let resolver = &state.deps.app_state.tenant_resolver;
    resolver
        .tenant_for_account_domain(domain)
        .is_some_and(|tenant| !resolver.co_hosted_tenants_of(&tenant.tenant_id).is_empty())
}

/// Hand `stanza`, which the bound resource `sender` addressed to the
/// server domain or a service of another tenant of this process
/// ([`co_hosted_target`]), to what answers it for a remote principal, and
/// return the stanzas the sender receives in answer. `session` is the
/// occupancy generation of the sender's connection: a room seats the
/// occupant under it.
pub(crate) async fn offer(
    state: &WebSocketState,
    sender: &FullJid,
    session: OccupancySessionGeneration,
    target: CoHostedTarget,
    stanza: Stanza,
) -> Vec<Stanza> {
    let stanza = from_sender(stanza, sender);
    let home = target.served.local();
    let reachable = state.co_hosted.reachable();
    let answered = match reach(target.local, &stanza, reachable) {
        InboundReach::Room(operation) => {
            return rooms(state, sender, session, operation, stanza).await;
        }
        InboundReach::Space(operation) => {
            return spaces(state, sender, operation, stanza).await;
        }
        InboundReach::ServerDiscoInfo => server_answers::disco_info(&stanza, home),
        InboundReach::ServerDiscoItems => {
            let services = [
                (reachable.rooms, ServedService::Muc),
                (reachable.spaces, ServedService::Spaces),
            ]
            .into_iter()
            .filter(|(reached, _)| *reached)
            .flat_map(|(_, service)| target.served.domains_of(service))
            .map(DomainRef::to_owned)
            .collect();
            server_answers::disco_items(&stanza, home, services)
        }
        InboundReach::ServerPing => server_answers::ping(&stanza),
        // A response answers nothing this server asked a remote entity, and
        // nothing else is reached: it is refused as it is to a remote
        // principal.
        InboundReach::ServerResponse
        | InboundReach::CorrelatedResponse
        | InboundReach::AccountRequest(_)
        | InboundReach::Account
        | InboundReach::Refused(_) => server_answers::refusal(&stanza, home),
    };
    answered.into_iter().collect()
}

/// A request for the MUC service of another tenant, decided by its room
/// host for the sender as its remote occupant.
async fn rooms(
    state: &WebSocketState,
    sender: &FullJid,
    session: OccupancySessionGeneration,
    operation: RoomOperation,
    stanza: Stanza,
) -> Vec<Stanza> {
    let (Some(host), Ok(principal)) = (
        state.co_hosted.rooms.get(),
        RemotePrincipal::co_hosted(sender),
    ) else {
        return refuse(&stanza, unavailable());
    };
    match tokio::time::timeout(
        REQUEST_TIMEOUT,
        decide(state, host, principal, operation, stanza.clone(), session),
    )
    .await
    {
        Ok(stanzas) => stanzas,
        Err(_) => {
            tracing::warn!("a co-hosted occupant's room request timed out");
            refuse(&stanza, internal())
        }
    }
}

/// A request for the Spaces service of another tenant, decided by its
/// Spaces host for the sender as a remote principal.
async fn spaces(
    state: &WebSocketState,
    sender: &FullJid,
    operation: SpaceOperation,
    stanza: Stanza,
) -> Vec<Stanza> {
    let (Some(host), Ok(principal)) = (
        state.co_hosted.spaces.get(),
        RemotePrincipal::co_hosted(sender),
    ) else {
        return refuse(&stanza, unavailable());
    };
    let request = SpaceRequest {
        principal,
        operation,
        stanza: stanza.clone(),
    };
    // The Spaces host decides on a task of its own, as it does for a
    // request the S2S router hands it: a request the sender stops waiting
    // for still finishes what it started.
    let deciding = Arc::clone(host);
    let task = tokio::spawn(async move { deciding.handle(request).await });
    let Ok(Ok(reply)) = tokio::time::timeout(REQUEST_TIMEOUT, task).await else {
        tracing::warn!("a co-hosted principal's Spaces request was not decided");
        return refuse(&stanza, internal());
    };
    match reply {
        SpaceReply::Ordinary(answers) => answers.into_iter().take(MAX_SPACE_REPLIES).collect(),
        // A protected reply leaves only while the grant that allowed it is
        // current, as the transport checks one bound for a remote stream.
        SpaceReply::Protected(reply) => {
            let (answer, grant) = *reply;
            let element = match &answer {
                Stanza::Iq(iq) => minidom::Element::from(iq.as_ref().clone()),
                Stanza::Message(message) => minidom::Element::from(message.clone()),
                Stanza::Presence(presence) => minidom::Element::from(presence.clone()),
            };
            if !grant.permits_remote_effect(&element, AuthenticationStrength::Pkix) {
                return refuse(&stanza, unavailable());
            }
            grant
                .admit(|_| answer)
                .map_or_else(|| refuse(&stanza, unavailable()), |answer| vec![answer])
        }
    }
}

/// Decide one request as the S2S router has a remote occupant's decided:
/// the seat the occupant holds, or one opened for a join, and a second
/// request on a fresh seat when presence enters a room that no longer
/// seats the occupant (XEP-0045 §7.1).
async fn decide(
    state: &WebSocketState,
    host: &Arc<WebSocketLocalRooms>,
    principal: RemotePrincipal,
    operation: crate::s2s::route::RoomOperation,
    stanza: Stanza,
    session: OccupancySessionGeneration,
) -> Vec<Stanza> {
    let to = addressed(&stanza);
    let room = to
        .as_ref()
        .filter(|to| to.node().is_some())
        .map(Jid::to_bare);
    // The nickname the stanza addresses: a join's, a leave's, or the
    // occupant JID a XEP-0410 self-ping is sent to.
    let nick = to
        .as_ref()
        .and_then(|to| to.resource())
        .map(|nick| nick.as_str().to_owned());
    let occupant = principal.full();
    let held = match (&room, &occupant) {
        (Some(room), Some(occupant)) => seated(state, room, occupant, session).await,
        _ => false,
    };
    let entering =
        matches!(&stanza, Stanza::Presence(presence) if presence.type_ == PresenceType::None);
    let seat_for = |nick: String| {
        Some(Seat {
            room: room.clone()?,
            occupant: occupant.clone()?,
            nick,
            session,
            evidence: StreamEvidence::co_hosted(),
            snapshot: principal.generation(),
            owner: String::new(),
            lost_at_ms: None,
            updated_at_ms: chrono::Utc::now().timestamp_millis(),
        })
    };
    let mut joining = !held && entering && nick.is_some();
    let mut seat = if held || joining {
        seat_for(nick.clone().unwrap_or_default())
    } else {
        None
    };
    loop {
        // The room decides on a task of its own, as it does for a request
        // the S2S router hands it: the room's acceptance and fan-out do not
        // run on the sender's connection task, and a join the sender stops
        // waiting for still finishes what it started.
        let request = RoomRequest {
            principal: principal.clone(),
            operation,
            stanza: stanza.clone(),
            seat: seat.clone(),
            joining,
            taken: Taken::default(),
        };
        let deciding = Arc::clone(host);
        let Ok(answer) = tokio::spawn(async move { deciding.handle(request).await }).await else {
            tracing::warn!("a co-hosted occupant's room request was not decided");
            return refuse(&stanza, internal());
        };
        if answer.seat == SeatChange::Rejoin && !joining {
            joining = true;
            seat = seat_for(nick.clone().unwrap_or_default());
            continue;
        }
        return answer.stanzas;
    }
}

/// Whether the room `room` seats `occupant` under the occupancy generation
/// of its connection.
async fn seated(
    state: &WebSocketState,
    room: &BareJid,
    occupant: &FullJid,
    session: OccupancySessionGeneration,
) -> bool {
    let Ok(Some(actor)) = get_room_actor_result(state, room).await else {
        return false;
    };
    actor
        .ask(GetOccupantSessionGeneration {
            jid: occupant.clone(),
        })
        .reply_timeout(SEAT_ASK_TIMEOUT)
        .await
        .ok()
        .flatten()
        == Some(session)
}

/// `stanza` as its sender's home stamps it: from the bound full JID,
/// whatever the client wrote.
fn from_sender(stanza: Stanza, sender: &FullJid) -> Stanza {
    let from = Some(Jid::from(sender.clone()));
    match stanza {
        Stanza::Iq(iq) => Stanza::Iq(Box::new(match *iq {
            Iq::Get {
                to, id, payload, ..
            } => Iq::Get {
                from,
                to,
                id,
                payload,
            },
            Iq::Set {
                to, id, payload, ..
            } => Iq::Set {
                from,
                to,
                id,
                payload,
            },
            Iq::Result {
                to, id, payload, ..
            } => Iq::Result {
                from,
                to,
                id,
                payload,
            },
            Iq::Error {
                to,
                id,
                payload,
                error,
                ..
            } => Iq::Error {
                from,
                to,
                id,
                payload,
                error,
            },
        })),
        Stanza::Message(mut message) => {
            message.from = from;
            Stanza::Message(message)
        }
        Stanza::Presence(mut presence) => {
            presence.from = from;
            Stanza::Presence(presence)
        }
    }
}

fn addressed(stanza: &Stanza) -> Option<Jid> {
    match stanza {
        Stanza::Iq(iq) => iq.to().cloned(),
        Stanza::Message(message) => message.to.clone(),
        Stanza::Presence(presence) => presence.to.clone(),
    }
}

fn unavailable() -> StanzaError {
    StanzaError::new(
        ErrorType::Cancel,
        DefinedCondition::ServiceUnavailable,
        "en",
        "The service is unavailable.",
    )
}

fn internal() -> StanzaError {
    StanzaError::new(
        ErrorType::Wait,
        DefinedCondition::InternalServerError,
        "en",
        "The room could not answer in time; try again.",
    )
}
