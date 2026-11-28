//! Rooms of the other tenants this server process hosts, as the accounts of
//! a tenant that federates with them reach them (XEP-0045; ADR-0020 D10 and
//! D8 at the effect boundary; ADR-0021 tenant isolation).
//!
//! One process may host several tenants, each its own XMPP domain with its
//! own MUC service (`rawkode.chat` and `waddle.social`, say). An account of
//! one tenant is never an account of another: to every other tenant it is a
//! remote principal, exactly as an account of an independent server reached
//! over S2S would be. When `rawkode@rawkode.chat/web` addresses
//! `chat@muc.waddle.social`, the stanza therefore crosses the tenant
//! boundary through the same room host that serves occupants arriving on an
//! inbound S2S stream ([`WebSocketLocalRooms`]):
//!
//! - the two tenants must federate: each lists the other in its manifest's
//!   `federation.peers` (`TenantHostResolver::co_hosted_federation`);
//!   otherwise the sender's home answers `remote-server-not-found`, as it
//!   does for any domain it has no route to;
//! - the sender is a [`RemotePrincipal`] of its own home, with
//!   [`StreamEvidence::co_hosted`] evidence: no stream carried it, because
//!   this process authenticated the account itself. The room's tenant admits
//!   its home through its federation, not through the S2S snapshot
//!   (`PrincipalPolicy::with_co_hosted`), never as a trusted home: its bans
//!   and member-level grants are honoured, privileged standing and room
//!   moderation are not;
//! - the room host then decides everything as for any remote occupant: the
//!   room must have its `federated` setting on (otherwise it answers as a
//!   room that does not exist), its membership and ban rules apply, a remote
//!   principal creates no room, and only the reviewed operations reach it,
//!   each stanza rebuilt from an allowlist of payloads.
//!
//! What the room's tenant learns of the guest is what any server learns of a
//! remote occupant: its full JID, its reduced presence and the messages it
//! sends to the room. No account, session, roster, inbox, archive or
//! credential of the guest's tenant is read for the room, and the guest's
//! session reads nothing of the room's tenant except the room's own
//! answers. The guest's own home keeps delivering to its resource: the
//! room's traffic for the occupant reaches the resource's connection on this
//! process as a remote room's traffic reaches a resource through its home.
//!
//! The occupant's seat is its connection's occupancy generation, which the
//! room seats it under; leaving, a lost connection and a superseded session
//! are handled by the connection's own cleanup, which leaves every room of
//! the process that seats the full JID under that generation.
//!
//! Limits: only the default tenant's rooms host guests from other tenants,
//! because grant decisions are still made for the default tenant's account
//! domain alone; and a room another replica holds is not reached (the room
//! host carries no request between replicas for this path).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use jid::{BareJid, FullJid, Jid};
use waddle_xmpp::muc::room_actor::{GetOccupantSessionGeneration, LeaveSessionSelector};
use waddle_xmpp::muc::MucRemovalCause;
use waddle_xmpp::Stanza;
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::presence::Type as PresenceType;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

use super::cleanup::{get_room_actor_result, sweep_abandoned_room_occupancy};
use super::s2s_rooms::{refuse, WebSocketLocalRooms};
use super::WebSocketState;
use crate::destination::{unroutable_iq_reply, unroutable_reply, UnroutableReason};
use crate::permissions::host_grant::StreamEvidence;
use crate::s2s::route::{
    reach, InboundReach, LocalRooms, LocalTarget, Reachable, RemotePrincipal, RoomRequest, Seat,
    SeatChange, Taken,
};

/// Longest the room host takes for one request of a co-hosted occupant,
/// as the S2S router allows for one of a remote occupant.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest the room actor takes to say whether it seats the sender.
const SEAT_ASK_TIMEOUT: Duration = Duration::from_secs(2);

/// The room host the accounts of federating tenants reach this process's
/// rooms through. It is attached once the WebSocket state exists, since the
/// host holds that state weakly.
#[derive(Default)]
pub(crate) struct CoHostedRooms {
    host: OnceLock<Arc<WebSocketLocalRooms>>,
}

impl CoHostedRooms {
    /// Host the rooms of `state` for the accounts of the tenants it
    /// federates with. Only the first attachment counts.
    pub(crate) fn attach(state: &Arc<WebSocketState>) {
        let _ = state
            .co_hosted_rooms
            .host
            .set(Arc::new(WebSocketLocalRooms::new(state, None)));
    }

    fn host(&self) -> Option<&Arc<WebSocketLocalRooms>> {
        self.host.get()
    }
}

/// What the address a bound resource sent a stanza to is, when it is at
/// the MUC service of another tenant of this process.
pub(crate) enum CoHostedTarget {
    /// A room service of a tenant the sender's tenant federates with, named
    /// by that tenant's account domain.
    Federated { room_domain: jid::DomainPart },
    /// A room service of another tenant, which does not federate with the
    /// sender's.
    NotFederated,
}

/// Whether `to` is at the MUC service of a tenant of this process other
/// than the tenant of `sender` that the sender's tenant names as a peer or
/// is named by, and whether the two federate. `None` for every other
/// address: the sender's own tenant's rooms, the rooms of a tenant neither
/// side names, which keep the routing they had before, and every address on
/// a server that hosts one tenant.
pub(crate) fn co_hosted_target(
    state: &WebSocketState,
    sender: &FullJid,
    to: Option<&Jid>,
) -> Option<CoHostedTarget> {
    let resolver = &state.deps.app_state.tenant_resolver;
    let room_tenant = resolver.co_hosted_tenant_for_muc(to?.domain().as_str())?;
    let home = resolver.co_hosted_tenant_for_domain(sender.domain().as_str())?;
    if home.tenant_id == room_tenant.tenant_id {
        return None;
    }
    if resolver.co_hosted_federation(&home.tenant_id, &room_tenant.tenant_id) {
        Some(CoHostedTarget::Federated {
            room_domain: room_tenant.xmpp_domain,
        })
    } else if resolver.co_hosted_federation_listed(&home.tenant_id, &room_tenant.tenant_id) {
        Some(CoHostedTarget::NotFederated)
    } else {
        None
    }
}

/// Whether the accounts at `domain` can reach the rooms of at least one
/// other tenant of this process: the tenant federates with another.
pub(crate) fn federates(state: &WebSocketState, domain: &str) -> bool {
    let resolver = &state.deps.app_state.tenant_resolver;
    resolver
        .co_hosted_tenant_for_domain(domain)
        .is_some_and(|tenant| !resolver.co_hosted_peers(&tenant.tenant_id).is_empty())
}

/// Hand `stanza`, which the bound resource `sender` addressed to a room
/// service of another tenant of this process ([`co_hosted_target`]), to
/// that tenant's room host, and return the stanzas the sender receives in
/// answer. `session` is the occupancy generation of the sender's
/// connection: the room seats the occupant under it.
pub(crate) async fn offer(
    state: &WebSocketState,
    sender: &FullJid,
    session: OccupancySessionGeneration,
    target: CoHostedTarget,
    stanza: Stanza,
) -> Vec<Stanza> {
    let stanza = from_sender(stanza, sender);
    let room_domain = match target {
        CoHostedTarget::Federated { room_domain } => room_domain,
        CoHostedTarget::NotFederated => {
            leave_unfederated(state, &stanza, sender, session).await;
            return not_routed(&stanza, sender);
        }
    };
    if room_domain.as_str() != state.deps.auth_state.xmpp_domain {
        return refuse(
            &stanza,
            StanzaError::new(
                ErrorType::Cancel,
                DefinedCondition::ServiceUnavailable,
                "en",
                "The rooms of this server do not host members of other servers yet.",
            ),
        );
    }
    let InboundReach::Room(operation) = reach(
        LocalTarget::Service(crate::destination::ServedService::Muc),
        &stanza,
        Reachable {
            rooms: true,
            spaces: false,
        },
    ) else {
        return refuse(&stanza, unavailable());
    };
    let (Some(host), Ok(principal)) = (
        state.co_hosted_rooms.host(),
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

/// A guest's leave of a room whose tenant no longer federates with its own
/// (a manifest changed while it was seated): the room removes the occupancy
/// itself, since no request of the guest reaches it any more, and those who
/// stay are told with status 333 (XEP-0045 §11.1).
async fn leave_unfederated(
    state: &WebSocketState,
    stanza: &Stanza,
    sender: &FullJid,
    session: OccupancySessionGeneration,
) {
    let Stanza::Presence(presence) = stanza else {
        return;
    };
    let Some(room) = presence
        .to
        .as_ref()
        .filter(|to| to.node().is_some())
        .map(Jid::to_bare)
    else {
        return;
    };
    if presence.type_ != PresenceType::Unavailable || !seated(state, &room, sender, session).await {
        return;
    }
    sweep_abandoned_room_occupancy(
        state,
        &room,
        sender,
        LeaveSessionSelector::Generation(session),
        MucRemovalCause::TechnicalProblem,
    )
    .await;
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

/// The answer of the sender's home for a room service it has no route to,
/// as for any domain while S2S is off: `remote-server-not-found` from the
/// addressed JID.
fn not_routed(stanza: &Stanza, sender: &FullJid) -> Vec<Stanza> {
    let home = sender.domain().to_owned();
    let sender = Jid::from(sender.clone());
    match stanza {
        Stanza::Iq(iq) => {
            unroutable_iq_reply(iq, &sender, &home, UnroutableReason::FederationDisabled)
                .map(|reply| Stanza::Iq(Box::new(reply)))
                .into_iter()
                .collect()
        }
        _ => unroutable_reply(stanza, &sender, &home, UnroutableReason::FederationDisabled)
            .into_iter()
            .collect(),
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
