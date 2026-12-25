//! The call commands of a room, as a host from another tenant of this
//! process uses them (XEP-0050, XEP-0030; ADR-0020 D8, #3349).
//!
//! A visitor whose standing in the room counts
//! ([`room_standing`](crate::server::routes::websocket::room_standing))
//! controls the room's call as a local moderator does: the request runs
//! through the same handlers, for the tenant that owns the room, and is
//! recorded in that tenant's trail. The visitor's own tenant is not asked.
//!
//! Only the commands in [`HOST_COMMANDS`] cross, and only while the owning
//! tenant offers its calls to visitors. No command that administers a tenant
//! or renames a group conversation does. Every request is charged to the
//! visitor before it costs the owner anything. A stream from another server
//! never reaches this module.

use jid::{BareJid, FullJid, Jid};
use waddle_xmpp::admin::{
    NS_CALL_ADMIT, NS_CALL_DENY, NS_CALL_LOCK, NS_CALL_MUTE_ALL, NS_CALL_REMOVE, NS_CALL_UNLOCK,
    NS_CALL_WAITING_ROOM,
};
use waddle_xmpp::disco::{parse_disco_info_query, parse_disco_items_query};
use waddle_xmpp::xep::xep0050::{NODE_COMMANDS, NS_COMMANDS};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::StanzaError;

use super::commands::{handle_command_iq, CommandTargets};
use super::disco_info::room_command_info_for_visitor;
use super::errors::{forbidden_iq_error, item_not_found_iq_error};
use super::room_commands::{offered_room_commands, RoomCommandError};
use super::sans_io::charge_muji_action;
use super::{build_command_items, build_iq_error_xml_typed, iq_to_xml, visitor_calls};
use crate::server::routes::websocket::room_standing::void_host;
use crate::server::routes::websocket::tenancy::TenantContext;
use crate::server::routes::websocket::WebSocketState;

/// The commands a visitor may discover and run.
const HOST_COMMANDS: [&str; 7] = [
    NS_CALL_MUTE_ALL,
    NS_CALL_REMOVE,
    NS_CALL_ADMIT,
    NS_CALL_DENY,
    NS_CALL_LOCK,
    NS_CALL_UNLOCK,
    NS_CALL_WAITING_ROOM,
];

/// What a visitor asks of a room's commands.
enum Request {
    Run,
    List,
    Describe,
}

impl Request {
    fn of(iq: &Iq) -> Option<Self> {
        match iq {
            Iq::Set { payload, .. } if payload.is("command", NS_COMMANDS) => payload
                .attr("node")
                .is_some_and(|node| HOST_COMMANDS.contains(&node))
                .then_some(Self::Run),
            Iq::Get { .. } => {
                if let Ok(query) = parse_disco_items_query(iq) {
                    return (query.node.as_deref() == Some(NODE_COMMANDS)).then_some(Self::List);
                }
                let node = parse_disco_info_query(iq).ok()?.node?;
                (node == NODE_COMMANDS || HOST_COMMANDS.contains(&node.as_str()))
                    .then_some(Self::Describe)
            }
            _ => None,
        }
    }
}

/// Answer `iq`, which the bound resource `sender` of another tenant sent to
/// a room of `owner`. `None` when it is no request about the room's call
/// commands, or `owner` does not offer its calls to visitors: it is then
/// answered as any other request of a remote principal is.
pub(super) async fn answer(
    iq: &Iq,
    sender: &FullJid,
    owner: &TenantContext,
    state: &WebSocketState,
) -> Option<Vec<String>> {
    let room = iq
        .to()
        .filter(|to| to.resource().is_none() && to.node().is_some())
        .map(Jid::to_bare)
        .filter(|room| owner.serves_rooms() && room.domain().as_str() == owner.services().muc)?;
    let request = Request::of(iq)?;
    if !visitor_calls::offered_by(state, owner) {
        return None;
    }
    // The sender's home stamps its address, whatever the client wrote.
    let mut iq = iq.clone();
    *iq.from_mut() = Some(Jid::from(sender.clone()));
    if let Some(error) = charge_muji_action(state, sender) {
        return Some(refused(&iq, error));
    }
    Some(match request {
        Request::Run => run(&iq, &room, sender, owner, state).await,
        Request::List => list(&iq, &room, sender, state).await,
        Request::Describe => room_command_info_for_visitor(state, &iq, &room, sender, owner).await,
    })
}

async fn run(
    iq: &Iq,
    room: &BareJid,
    sender: &FullJid,
    owner: &TenantContext,
    state: &WebSocketState,
) -> Vec<String> {
    // A host whose standing no longer counts is told why, and not that a
    // moderator role is required, which the room still shows it to hold.
    if let Some(void) = void_host(state, room, sender).await {
        if matches!(iq, Iq::Set { payload, .. } if matches!(payload.attr("node"), Some(NS_CALL_ADMIT | NS_CALL_DENY)))
        {
            return refused(iq, item_not_found_iq_error("Requested item not found."));
        }
        return refused(iq, forbidden_iq_error(&void.reason()));
    }
    let services = owner.services();
    handle_command_iq(
        iq,
        state,
        CommandTargets {
            domain: owner.domain(),
            muc_domain: services.muc.as_str(),
            extensions_domain: services.extensions.as_str(),
            push_domain: services.push.as_str(),
        },
        None,
        Some(sender),
        None,
    )
    .await
}

async fn list(iq: &Iq, room: &BareJid, sender: &FullJid, state: &WebSocketState) -> Vec<String> {
    if let Some(void) = void_host(state, room, sender).await {
        return refused(iq, forbidden_iq_error(&void.reason()));
    }
    match offered_room_commands(state, room, Some(sender)).await {
        Ok(offered) => {
            let commands: Vec<(&str, &str)> = offered
                .iter()
                .filter(|(node, _)| HOST_COMMANDS.contains(&node.as_str()))
                .map(|(node, name)| (node.as_str(), name.as_str()))
                .collect();
            if commands.is_empty() {
                return refused(iq, item_not_found_iq_error("Requested item not found."));
            }
            vec![iq_to_xml(build_command_items(iq, &commands, room.as_str()))]
        }
        // Whether a hidden room exists is not told.
        Err(RoomCommandError::Hidden | RoomCommandError::MissingRoom) => {
            refused(iq, item_not_found_iq_error("Requested item not found."))
        }
        Err(error) => refused(iq, error.stanza_error("Requested item not found.")),
    }
}

fn refused(iq: &Iq, error: StanzaError) -> Vec<String> {
    vec![build_iq_error_xml_typed(
        iq.id(),
        iq.to().map(Jid::as_str),
        iq.from().map(Jid::as_str),
        error,
    )]
}
