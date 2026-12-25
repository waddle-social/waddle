//! The call mixer of a tenant, as the accounts of the other tenants of this
//! process reach it (XEP-0030, XEP-0166, XEP-0272; ADR-0020 D10, ADR-0023).
//!
//! Such an account is a visitor to the tenant that owns the mixer. While
//! that tenant offers calls and lets visitors in (`calls.visitorsEnabled`),
//! its mixer is described to them, and a visitor seated in one of its rooms
//! joins the room's call as a local occupant does: the request runs through
//! the same handlers with the owner's domains, call policy and SFU. The
//! visitor's own tenant is not asked.
//!
//! Only the mixer's bare address answers, and only for room calls:
//!
//! - a request to a resource of it would be a 1:1 negotiation, so it is
//!   refused before the Jingle handlers see it;
//! - the room must be on the MUC service of the tenant whose mixer was
//!   addressed;
//! - an action on a running call is taken for a session the visitor started
//!   on this process, or for a room that seats it. Anything else names an
//!   unknown session, and costs no database read;
//! - the visitor is charged in the limiter a local member's room-call
//!   requests are, before a request costs the owner anything.
//!
//! Switching visitors off closes calls to new visitors. It removes nobody:
//! a visitor in a call stays in it and can renew its relay credentials or hang up.
//!
//! An S2S stream never reaches this module: the mixer stays refused to the
//! accounts of other servers (`s2s::route::reach`).

use jid::{BareJid, FullJid, Jid};
use minidom::Element;
use waddle_sfu::{CallId, Identity, SessionBinding};
use waddle_xmpp::disco::{
    build_disco_items_response, parse_disco_items_query, DISCO_INFO_NS, DISCO_ITEMS_NS,
};
use waddle_xmpp::muc::room_actor::GetOccupantVoice;
use waddle_xmpp::protocol::handlers::jingle::{
    calls_mixer_jid, room_is_on_local_muc_service, unknown_session_error,
};
use waddle_xmpp::protocol::ConnectionPhase;
use waddle_xmpp::telemetry::attributes::{CallSetupFailureReason, TenantLabel};
use waddle_xmpp::telemetry::call::record_call_setup_rejected;
use waddle_xmpp::xep::xep0166::NS_JINGLE;
use waddle_xmpp::xep::xep0215::NS_EXT_DISCO;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::{Action, Jingle, SessionId};
use xmpp_parsers::stanza_error::StanzaError;

use super::disco_info::calls_mixer_info;
use super::errors::{
    bad_request_iq_error, forbidden_iq_error, item_not_found_iq_error, service_unavailable_iq_error,
};
use super::jingle_muji_gate::relayed_muji_room;
use super::sans_io::{charge_muji_action, handle_charged_jingle_iq};
use super::{build_iq_error_xml_typed, IqConnState, IqHandlerContext};
use crate::server::routes::websocket::frame::ResponseBatch;
use crate::server::routes::websocket::tenancy::TenantContext;
use crate::server::routes::websocket::{get_room_actor_result, iq_to_xml, Session, WebSocketState};
use crate::server::tenant_routing::TenantHostResolver;

/// Whether `owner` offers its room calls to visitors now.
pub(crate) fn offered_by(state: &WebSocketState, owner: &TenantContext) -> bool {
    state.serves_calls(owner.domain()) && lets_visitors_in(state, owner)
}

fn lets_visitors_in(state: &WebSocketState, owner: &TenantContext) -> bool {
    state
        .deps
        .app_state
        .tenant_resolver
        .lets_visitors_in(owner.tenant_id())
}

/// Why `account` may not enter the call of `room` now, when it is a visitor
/// to the room's tenant and that tenant has switched visitors off.
pub(crate) fn closed_to(
    resolver: &TenantHostResolver,
    room: &BareJid,
    account: &BareJid,
) -> Option<StanzaError> {
    let host = resolver.host_of_visitor(room, account)?;
    (!resolver.lets_visitors_in(&host.tenant_id)).then(closed)
}

fn closed() -> StanzaError {
    forbidden_iq_error("visitors cannot join calls on this server")
}

/// Answer `iq`, which the bound resource `sender` of another tenant sent to
/// an address at the mixer domain of `owner`.
pub(super) async fn answer(
    mut iq: Iq,
    sender: &FullJid,
    owner: &TenantContext,
    state: &WebSocketState,
    authenticated_session: Option<&Session>,
    phase: &ConnectionPhase,
    conn_state: &mut IqConnState<'_>,
) -> ResponseBatch {
    // The sender's home stamps its address, whatever the client wrote.
    *iq.from_mut() = Some(Jid::from(sender.clone()));
    let answered = if iq.to() == Some(&Jid::from(calls_mixer_jid(owner.domain()))) {
        match &iq {
            Iq::Get { payload, .. } | Iq::Set { payload, .. } if payload.ns() == NS_EXT_DISCO => {
                return super::relay_credentials::answer(
                    &iq,
                    Some(sender),
                    owner,
                    state,
                    conn_state,
                )
                .await;
            }
            Iq::Get { payload, .. } if payload.is("query", DISCO_INFO_NS) => {
                describe(&iq, owner, state)
            }
            Iq::Get { payload, .. } if payload.is("query", DISCO_ITEMS_NS) => {
                list(&iq, owner, state)
            }
            Iq::Set { payload, .. } if payload.is("jingle", NS_JINGLE) => {
                match admit(&iq, payload, sender, owner, state).await {
                    Ok(()) => {
                        return negotiate(
                            &iq,
                            owner,
                            state,
                            authenticated_session,
                            phase,
                            conn_state,
                        )
                        .await;
                    }
                    Err(error) => Err(error),
                }
            }
            _ => Err(unavailable().into()),
        }
    } else {
        Err(unavailable().into())
    };
    match answered {
        Ok(reply) => vec![iq_to_xml(reply)].into(),
        Err(error) => refused(&iq, *error),
    }
}

fn unavailable() -> StanzaError {
    service_unavailable_iq_error("Service unavailable at this address.")
}

fn refused(iq: &Iq, error: StanzaError) -> ResponseBatch {
    vec![build_iq_error_xml_typed(
        iq.id(),
        iq.to().map(Jid::as_str),
        iq.from().map(Jid::as_str),
        error,
    )]
    .into()
}

/// XEP-0030 `disco#info` of the mixer.
fn describe(
    iq: &Iq,
    owner: &TenantContext,
    state: &WebSocketState,
) -> Result<Iq, Box<StanzaError>> {
    if !offered_by(state, owner) {
        return Err(unavailable().into());
    }
    calls_mixer_info(iq)
}

/// XEP-0030 `disco#items` of the mixer, which has none.
fn list(iq: &Iq, owner: &TenantContext, state: &WebSocketState) -> Result<Iq, Box<StanzaError>> {
    if !offered_by(state, owner) {
        return Err(unavailable().into());
    }
    match parse_disco_items_query(iq) {
        Ok(query) if query.node.is_none() => Ok(build_disco_items_response(iq, &[], None)),
        Ok(_) => Err(item_not_found_iq_error("Unknown disco#items node.").into()),
        Err(_) => Err(bad_request_iq_error("Malformed IQ payload.").into()),
    }
}

/// Whether the Jingle request `payload` is about a room call of `owner` the
/// visitor may act on. Its seat, its voice and the call's own limits are
/// decided by the handlers behind this, as for a local occupant.
///
/// Every request is charged to the visitor once, before it costs the owner a
/// metric, an ask or a read. A hang-up that ends the visitor's own call is
/// free, so the limit never keeps anybody in one. It is free once: the call
/// is over after it. Any other hang-up is charged, one for a session the
/// visitor has already left or for another session than its call's included,
/// unless it names no room of the owner and is refused for nothing.
async fn admit(
    iq: &Iq,
    payload: &Element,
    sender: &FullJid,
    owner: &TenantContext,
    state: &WebSocketState,
) -> Result<(), Box<StanzaError>> {
    let jingle = Jingle::try_from(payload.clone());
    let hang_up = matches!(&jingle, Ok(jingle) if jingle.action == Action::SessionTerminate);
    if !hang_up {
        charge(state, sender)?;
    }
    let Ok(jingle) = jingle else {
        return Err(bad_request_iq_error("malformed <jingle/> stanza").into());
    };
    let on_owner = |room: &BareJid| {
        owner.serves_rooms()
            && room_is_on_local_muc_service(room, Some(owner.services().muc.as_str()))
    };
    let named = relayed_muji_room(iq);
    if jingle.action == Action::SessionInitiate {
        let refuse = |reason, error: StanzaError| {
            record_call_setup_rejected(reason, TenantLabel::of(owner.tenant_id()));
            Err(Box::new(error))
        };
        return match named {
            None => refuse(
                CallSetupFailureReason::BadRequest,
                bad_request_iq_error("a call at this address names its room in <muji/>"),
            ),
            Some(room) if !on_owner(&room) => refuse(
                CallSetupFailureReason::BadRequest,
                bad_request_iq_error("Muji room JID must reference a MUC room on this server"),
            ),
            Some(_) if !lets_visitors_in(state, owner) => {
                refuse(CallSetupFailureReason::NotAuthorized, closed())
            }
            Some(_) => Ok(()),
        };
    }
    let started = state
        .muji_session_rooms
        .room_of(sender, &jingle.sid.0)
        .filter(on_owner);
    let room = match (named, &started) {
        (Some(named), _) if on_owner(&named) => named,
        (None, Some(started)) => started.clone(),
        _ => return Err(unknown_session_error().into()),
    };
    if hang_up && !ends_own_call(state, &room, sender, &jingle.sid) {
        charge(state, sender)?;
    }
    if started.as_ref() == Some(&room)
        || in_call(state, &room, sender)
        || seats(state, &room, sender).await
    {
        Ok(())
    } else {
        Err(unknown_session_error().into())
    }
}

/// Whether hanging up `sid` takes `visitor` out of the call of `room`: it has
/// a place there, under that session or under none that is known.
fn ends_own_call(
    state: &WebSocketState,
    room: &BareJid,
    visitor: &FullJid,
    sid: &SessionId,
) -> bool {
    let (Some(sfu), Ok(call)) = (
        state.deps.protocol.sfu.as_ref(),
        CallId::try_new(room.as_str()),
    ) else {
        return false;
    };
    let identity = Identity::from_jid(visitor.clone());
    sfu.has_call_participant(&call, &identity)
        && sfu
            .participant_session_binding(&call, &identity)
            .is_none_or(|bound| {
                SessionBinding::try_new(sid.0.clone()).is_ok_and(|sid| sid == bound)
            })
}

fn charge(state: &WebSocketState, visitor: &FullJid) -> Result<(), Box<StanzaError>> {
    charge_muji_action(state, visitor).map_or(Ok(()), |error| Err(error.into()))
}

/// Whether `room` seats `visitor` now.
async fn seats(state: &WebSocketState, room: &BareJid, visitor: &FullJid) -> bool {
    let Ok(Some(actor)) = get_room_actor_result(state, room).await else {
        return false;
    };
    let seat = GetOccupantVoice {
        jid: visitor.clone(),
    };
    matches!(actor.ask(seat).await, Ok(Some(_)))
}

/// Whether `visitor` holds a place in the call of `room` on this process.
pub(crate) fn in_call(state: &WebSocketState, room: &BareJid, visitor: &FullJid) -> bool {
    let (Some(sfu), Ok(call)) = (
        state.deps.protocol.sfu.as_ref(),
        CallId::try_new(room.as_str()),
    ) else {
        return false;
    };
    sfu.has_call_participant(&call, &Identity::from_jid(visitor.clone()))
}

/// Run an admitted request through the handlers a local occupant's request
/// takes, for the tenant that owns the call. The connection stays the
/// visitor's: its registry owner and occupancy generation fence the setup.
async fn negotiate(
    iq: &Iq,
    owner: &TenantContext,
    state: &WebSocketState,
    authenticated_session: Option<&Session>,
    phase: &ConnectionPhase,
    conn_state: &mut IqConnState<'_>,
) -> ResponseBatch {
    let services = owner.services();
    let mixer = iq.to().map(Jid::as_str);
    let request = IqHandlerContext {
        iq,
        id: iq.id(),
        payload_ns: NS_JINGLE,
        target_to: mixer,
        has_destroy: false,
        domain: owner.domain(),
        muc_domain: services.muc.as_str(),
        upload_domain: services.upload.as_str(),
        spaces_domain: services.spaces.as_str(),
        community_domain: services.community.as_str(),
        extensions_domain: services.extensions.as_str(),
        push_domain: services.push.as_str(),
        response_from: mixer,
        response_to: iq.from().map(Jid::as_str),
    };
    let mut visiting = IqConnState {
        carbons_enabled: &mut *conn_state.carbons_enabled,
        roster_interested: &mut *conn_state.roster_interested,
        blocklist_interested: &mut *conn_state.blocklist_interested,
        occupancy_session: conn_state.occupancy_session,
        registry_owner: conn_state.registry_owner,
        state_machine: conn_state.state_machine.as_deref_mut(),
        ordered_relay_origin: conn_state.ordered_relay_origin.clone(),
        active_inference_sessions: conn_state.active_inference_sessions.as_deref_mut(),
        tenant: owner,
    };
    handle_charged_jingle_iq(request, state, authenticated_session, phase, &mut visiting)
        .await
        .map_or_else(|| refused(iq, unavailable()), Into::into)
}
