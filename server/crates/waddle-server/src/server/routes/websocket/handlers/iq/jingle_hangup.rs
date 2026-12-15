//! A session-terminate has one owner from authorization through delivery.
//! The socket wait is bounded. The writer and the committed effects outlive it.

use std::sync::Arc;
use std::time::Duration;

use jid::{BareJid, FullJid};
use tokio::sync::oneshot;
use waddle_sfu::{CallBindingId, TeardownResolution};
use waddle_xmpp::protocol::handlers::jingle::PendingHangup;
use waddle_xmpp::protocol::OutboundEvent;
use waddle_xmpp::Stanza;
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::StanzaError;

use super::{
    jingle_muji_gate, service_unavailable_iq_error, stanza_to_xml, IqConnState, WebSocketState,
};
use crate::server::routes::interpret::route_to_connection;
use crate::server::routes::muc_muji_clear::{
    clear_muji_presence_only_bound, enqueue_muji_presence_clear_only, WebhookEffectOutcome,
};
use crate::server::routes::websocket::interpret_loop::build_interpret_deps;

pub(super) fn failure(result: TeardownResolution) -> StanzaError {
    service_unavailable_iq_error(if result == TeardownResolution::Superseded {
        "call registration changed during hangup"
    } else {
        "call teardown persistence unavailable"
    })
}

async fn clear_room(
    state: &WebSocketState,
    room: &BareJid,
    sender: &FullJid,
    occupant: OccupancySessionGeneration,
    iq: &Iq,
    binding_id: Option<CallBindingId>,
) {
    let session = jingle_muji_gate::muji_session_terminate_session(iq);
    let outcome =
        clear_muji_presence_only_bound(state, room, sender, binding_id, Some(occupant)).await;
    match outcome {
        WebhookEffectOutcome::Completed => {}
        WebhookEffectOutcome::Retryable(_) => {
            // A temporary failure to reach the room must not lose the leave.
            if enqueue_muji_presence_clear_only(state, room, sender, binding_id, Some(occupant))
                .await
                .is_err()
            {
                return;
            }
        }
        WebhookEffectOutcome::Stale | WebhookEffectOutcome::Permanent(_) => return,
    }
    if let Some(session) = session {
        // A fresh publish can reuse the same SID before the actor answers.
        if let (Some(sfu), Ok(call)) = (
            state.deps.protocol.sfu.as_ref(),
            waddle_sfu::CallId::try_new(room.as_str()),
        ) {
            if sfu.has_call_participant(&call, &waddle_sfu::Identity::from_jid(sender.clone())) {
                return;
            }
        }
        state
            .muji_session_rooms
            .forget(sender, session.as_str(), room);
    }
}

pub(super) async fn respond(
    state: &Arc<WebSocketState>,
    connection: &mut IqConnState<'_>,
    sender: &FullJid,
    iq: &Iq,
    binding: Option<CallBindingId>,
    hangup: PendingHangup,
    events: Vec<OutboundEvent>,
) -> Vec<String> {
    let owner = connection.registry_owner.copied();
    let occupant = *connection.occupancy_session;
    let origin = connection.ordered_relay_origin.clone();
    let tenant = connection.tenant.clone();
    let sender = sender.clone();
    let request = iq.clone();
    let socket = Arc::downgrade(state);
    let (reply, mut receive) = oneshot::channel();
    state
        .deps
        .protocol
        .call_teardown_persistence
        .tracker()
        .spawn(async move {
            let result = hangup.complete().await;
            let Some(state) = socket.upgrade() else {
                return;
            };
            let mut replies = Vec::new();
            if let Err(reason) = result {
                let mut error =
                    Iq::from_error(request.id(), failure(reason)).with_to(sender.clone().into());
                *error.from_mut() = request.to().cloned();
                replies.push(Stanza::Iq(Box::new(error)));
            } else {
                if let Some(room) = jingle_muji_gate::muji_session_terminate_room(&request) {
                    clear_room(&state, &room, &sender, occupant, &request, binding).await;
                }
                // Jingle emits a local IQ result or a single peer route. Use
                // the interpreter's router so an offline peer still yields an ACK.
                let mut deps = build_interpret_deps(&state, None).with_ordered_relay_origin(origin);
                deps.local_domain = tenant.domain();
                for event in events {
                    match event {
                        OutboundEvent::SendStanza(stanza) => replies.push(*stanza),
                        OutboundEvent::RouteToConnection {
                            jid,
                            stanza,
                            call_setup,
                        } => {
                            replies.extend(
                                route_to_connection(&deps, jid, stanza, 0, call_setup).await,
                            );
                        }
                        _ => tracing::warn!("unexpected Jingle termination event"),
                    }
                }
            }
            if let Err(late) = reply.send(replies) {
                if let Some(owner) = owner {
                    // Never redirect a late local reply to a replacement socket.
                    for stanza in late {
                        let send = state
                            .deps
                            .protocol
                            .connection_registry
                            .send_to_if_owner(&sender, &owner, stanza);
                        if !matches!(tokio::time::timeout(Duration::from_secs(5), send).await,
                            Ok(result) if result.is_sent())
                        {
                            tracing::warn!(
                                "late Jingle response could not reach its original socket"
                            );
                        }
                    }
                }
            }
        });
    let replies = match tokio::time::timeout(Duration::from_secs(5), &mut receive).await {
        Ok(result) => result.ok(),
        Err(_) => {
            // Close then check for a send that won the deadline race. Either
            // the caller has the replies or the worker retains them, never both.
            receive.close();
            receive.try_recv().ok()
        }
    };
    replies
        .unwrap_or_default()
        .iter()
        .map(stanza_to_xml)
        .collect()
}
