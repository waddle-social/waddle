use super::extension_forms::CommandBoundary;
use super::permissions::stanza_error_from_parts;
use super::room_commands::{room_command_eligibility, RoomCommandStep};
use super::{
    build_command_result, build_xmpp_error_response, iq_to_xml, parse_command_from_iq,
    AdHocCommandCondition, BareJid, Command, CommandContext, CommandError, CommandResult,
    CommandStatus, FullJid, Jid, StanzaErrorCondition, StanzaErrorType, WebSocketState, XmppError,
};
use crate::server::routes::interpret::{deliver_direct_to_full, FullJidDeliveryOutcome};
use crate::server::routes::websocket::frame_backstop::{
    spawn_tracked_decoupled_streaming_inference, StreamingInferenceSession,
};
use crate::server::routes::websocket::ResolvedPrincipal;
use std::sync::Arc;
use waddle_xmpp::xep::RsmResponse;
use waddle_xmpp::Stanza;

/// Language of all responder-authored command text (XEP-0050 §2.4).
const RESPONSE_LANG: &str = "en";

pub(super) struct CommandTargets<'a> {
    pub(super) domain: &'a str,
    pub(super) muc_domain: &'a str,
    pub(super) extensions_domain: &'a str,
    pub(super) push_domain: &'a str,
}

fn command_result_to_stanza(
    request_iq: &xmpp_parsers::iq::Iq,
    node: &str,
    session_id: Option<String>,
    result: CommandResult,
) -> Stanza {
    let response_command = match result {
        CommandResult::Executing {
            form,
            session_id,
            notes,
            actions,
        } => {
            let mut command = Command::new(node.to_owned()).with_lang(RESPONSE_LANG);
            command.status = Some(CommandStatus::Executing);
            command.session_id = Some(session_id);
            command.form = Some(form);
            command.notes = notes;
            command.actions = actions;
            command
        }
        CommandResult::Completed {
            session_id: response_session_id,
            form,
            notes,
        } => {
            let mut command = Command::new(node.to_owned()).with_lang(RESPONSE_LANG);
            command.status = Some(CommandStatus::Completed);
            command.session_id = response_session_id.or(session_id);
            command.form = form;
            command.notes = notes;
            command
        }
        CommandResult::CompletedPage {
            session_id: response_session_id,
            form,
            next_cursor,
            notes,
        } => {
            let mut command = Command::new(node.to_owned()).with_lang(RESPONSE_LANG);
            command.status = Some(CommandStatus::Completed);
            command.session_id = response_session_id.or(session_id);
            command.form = Some(form);
            command.result_set = next_cursor.map(|cursor| RsmResponse::new().with_last(cursor));
            command.notes = notes;
            command
        }
        CommandResult::Canceled {
            session_id: response_session_id,
            notes,
        } => {
            let mut command = Command::new(node.to_owned()).with_lang(RESPONSE_LANG);
            command.status = Some(CommandStatus::Canceled);
            command.session_id = response_session_id.or(session_id);
            command.notes = notes;
            command
        }
        CommandResult::Error(err) => {
            let stanza_err = match err {
                XmppError::Stanza {
                    condition,
                    error_type,
                    text,
                } => stanza_error_from_parts(error_type, condition, text, None),
                XmppError::AdHocCommand { condition, text } => {
                    let (error_type, general) = condition.stanza_error();
                    let child = xmpp_parsers::minidom::Element::builder(
                        condition.element_name(),
                        waddle_xmpp::xep::xep0050::NS_COMMANDS,
                    )
                    .build();
                    stanza_error_from_parts(error_type, general, text, Some(child))
                }
                other => stanza_error_from_parts(
                    StanzaErrorType::Wait,
                    StanzaErrorCondition::InternalServerError,
                    Some(other.to_string()),
                    None,
                ),
            };
            let mut iq = xmpp_parsers::iq::Iq::from_error(request_iq.id().to_owned(), stanza_err);
            if let Some(to) = request_iq.to() {
                iq = iq.with_from(to.clone());
            }
            if let Some(from) = request_iq.from() {
                iq = iq.with_to(from.clone());
            }
            return Stanza::Iq(Box::new(iq));
        }
    };

    Stanza::Iq(Box::new(build_command_result(
        request_iq,
        &response_command,
    )))
}

/// The domain of the other active tenant `iq` addresses with a command that
/// administers a tenant, when it does: a command IQ sent to the bare server
/// JID of an active tenant that is not `session_domain`. Such a command is
/// answered here, by the handler that decides whether the session's
/// authenticated JID administers that tenant, rather than refused at the
/// boundary between tenants like any other stanza for their domain.
pub(super) fn other_tenant_admin_command_target(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    session_domain: &str,
) -> Option<String> {
    let xmpp_parsers::iq::Iq::Set { .. } = iq else {
        return None;
    };
    let to = iq.to()?;
    if to.resource().is_some() || to.node().is_some() || to.domain().as_str() == session_domain {
        return None;
    }
    let command = parse_command_from_iq(iq).ok()?;
    if !crate::admin::administers_addressed_tenant(&command.node) {
        return None;
    }
    state
        .deps
        .app_state
        .active_tenant_at_account_domain(to.domain().as_str())
        .map(|tenant| tenant.xmpp_domain.as_str().to_owned())
}

pub(super) async fn handle_command_iq(
    request_iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    targets: CommandTargets<'_>,
    principal: Option<ResolvedPrincipal<'_>>,
    bound_jid: Option<&FullJid>,
    active_inference_sessions: Option<&mut Vec<StreamingInferenceSession>>,
) -> Vec<String> {
    let sender_full_jid = match bound_jid.cloned() {
        Some(jid) => jid,
        None => {
            return vec![build_xmpp_error_response(
                request_iq,
                XmppError::not_authorized(Some("Authenticated session required".to_string())),
            )];
        }
    };
    let sender_jid: Jid = Jid::from(sender_full_jid.clone());

    let command = match parse_command_from_iq(request_iq) {
        Ok(command) => command,
        // XEP-0050 §4.4 malformed-action: the responder does not
        // understand the specified `action` attribute value. Map this
        // case to the command-namespaced `<malformed-action/>` child
        // rather than a bare `<bad-request/>` so generic XEP-0050
        // clients can distinguish it from other malformed requests.
        Err(CommandError::InvalidAction(_)) => {
            return vec![build_xmpp_error_response(
                request_iq,
                XmppError::ad_hoc_command(
                    AdHocCommandCondition::MalformedAction,
                    Some("unrecognised command action".to_string()),
                ),
            )];
        }
        Err(err) => {
            return vec![build_xmpp_error_response(
                request_iq,
                XmppError::bad_request(Some(format!("Invalid command request: {err}"))),
            )];
        }
    };

    let node = command.node.clone();
    let target = request_iq
        .to()
        .map(|jid| jid.to_bare().to_string())
        .unwrap_or_else(|| targets.domain.to_string());
    let boundary = CommandBoundary::classify(&node);
    let target_allowed = match boundary {
        // A command that administers a tenant may be addressed to any active
        // tenant's server JID: its handler decides, from the session's
        // authenticated JID, whether the sender administers that tenant.
        // Every other server command answers at the session's own domain.
        CommandBoundary::Server => {
            target.as_str() == targets.domain
                || (crate::admin::administers_addressed_tenant(&node)
                    && state
                        .deps
                        .app_state
                        .active_tenant_at_account_domain(&target)
                        .is_some())
        }
        CommandBoundary::Extensions => target.as_str() == targets.extensions_domain,
        CommandBoundary::PushService => target.as_str() == targets.push_domain,
        CommandBoundary::MucRoom => {
            match exact_bare_muc_room_target(request_iq, targets.muc_domain) {
                Some(room) => {
                    // Not by its action: in a session `execute`, or none, is
                    // the action the form named (XEP-0050 §3.4).
                    let registry = &state.deps.protocol.command_registry;
                    let step = if registry.continues_session(&command, &sender_jid).await {
                        RoomCommandStep::Continuation
                    } else {
                        RoomCommandStep::Offer
                    };
                    if let Err(error) =
                        room_command_eligibility(state, &room, bound_jid, &node, step)
                            .await
                            .and_then(|eligibility| eligibility.require_offered())
                    {
                        return vec![build_xmpp_error_response(request_iq, error.execute_error())];
                    }
                    true
                }
                None => false,
            }
        }
    };
    if !target_allowed {
        return vec![build_xmpp_error_response(
            request_iq,
            // XEP-0050 §4.4: the responding JID cannot find the requested
            // command node. This also hides whether a room exists or the
            // requester may use it.
            XmppError::item_not_found(Some("Command node not found on this service".to_string())),
        )];
    }
    let session_id = command.session_id.clone();
    if boundary == CommandBoundary::Extensions {
        // Extension commands run in the runtime of the session's own tenant,
        // never one a payload names; a tenant without extensions, or an
        // address no tenant serves now, has none.
        let Some(runtime) = state
            .tenant_of(&sender_full_jid.to_bare())
            .and_then(|tenant| state.extension_runtime(&tenant))
        else {
            return vec![build_xmpp_error_response(
                request_iq,
                XmppError::item_not_found(Some(
                    "Command node not found on this service".to_string(),
                )),
            )];
        };
        let ctx = CommandContext {
            from: sender_jid,
            authenticated_user_id: principal.map(|principal| principal.user_jid.clone()),
            iq: request_iq.clone(),
            command,
            tenant_id: Some(runtime.tenant_id().clone()),
            placement_generation: None,
            cancel_rx: None,
            chunk_tx: None,
        };
        let registry = Arc::clone(runtime.commands());
        let user_registry = state.deps.protocol.user_registry.clone();
        let sm_session_registry = Arc::clone(&state.deps.protocol.sm_session_registry);
        let shutdown = state.deps.shutdown.stop_token();
        let req_iq = request_iq.clone();
        let node_for_task = node.clone();
        let stream_id = format!("ext-cmd:{}:{}", req_iq.id(), node);
        let (session, _handle) = spawn_tracked_decoupled_streaming_inference(
            stream_id,
            16,
            shutdown,
            &state.deps.inference_stream_tasks,
            move |chunk_tx, cancel_rx| async move {
                let mut dispatch_ctx = ctx;
                dispatch_ctx.cancel_rx = Some(cancel_rx.clone());
                dispatch_ctx.chunk_tx = Some(chunk_tx);
                let result = match registry.dispatch(dispatch_ctx).await {
                    res if *cancel_rx.borrow()
                        && !matches!(res, CommandResult::Canceled { .. }) =>
                    {
                        CommandResult::Canceled {
                            session_id: session_id.clone(),
                            notes: vec![waddle_xmpp::commands::Note::info(
                                "Extension command canceled".to_owned(),
                            )],
                        }
                    }
                    res => res,
                };
                let reply_stanza =
                    command_result_to_stanza(&req_iq, &node_for_task, session_id, result);
                let _outcome: FullJidDeliveryOutcome = deliver_direct_to_full(
                    Some(&user_registry),
                    Some(&sm_session_registry),
                    &sender_full_jid,
                    &reply_stanza,
                    None,
                )
                .await;
            },
        );
        if let Some(sessions) = active_inference_sessions {
            sessions.retain(|existing| !existing.chunk_rx.is_closed());
            sessions.push(session);
        } else {
            tokio::spawn(async move {
                let mut s = session;
                while s.chunk_rx.recv().await.is_some() {}
            });
        }
        return Vec::new();
    }

    let registry = &state.deps.protocol.command_registry;
    let ctx = CommandContext {
        from: sender_jid,
        authenticated_user_id: principal.map(|principal| principal.user_jid.clone()),
        iq: request_iq.clone(),
        command,
        tenant_id: registry.tenant_id().cloned(),
        placement_generation: None,
        cancel_rx: None,
        chunk_tx: None,
    };
    let result = if crate::admin::calls::is_call_admin_command(&node) {
        crate::admin::calls::dispatch(registry, &state.deps.app_state, ctx).await
    } else {
        registry.dispatch(ctx).await
    };
    let reply = command_result_to_stanza(request_iq, &node, session_id, result);
    let Stanza::Iq(reply_iq) = reply else {
        return Vec::new();
    };
    vec![iq_to_xml(*reply_iq)]
}

fn exact_bare_muc_room_target(
    request_iq: &xmpp_parsers::iq::Iq,
    muc_domain: &str,
) -> Option<BareJid> {
    request_iq.to().and_then(|jid| {
        let bare = jid.to_bare();
        (jid.resource().is_none() && bare.domain().as_str() == muc_domain).then_some(bare)
    })
}

#[cfg(test)]
mod lang_tests {
    use super::*;
    use waddle_xmpp::xep::xep0004::{DataForm, FormType};

    /// XEP-0050 §2.4: responder-authored command text names its language,
    /// whichever status the result carries.
    #[test]
    fn a_paged_completed_result_names_its_language() {
        let request = xmpp_parsers::iq::Iq::Set {
            from: Some("alice@example.com/web".parse().expect("jid")),
            to: Some("example.com".parse().expect("jid")),
            id: "cmd-1".to_string(),
            payload: minidom::Element::bare("command", "http://jabber.org/protocol/commands"),
        };
        let stanza = command_result_to_stanza(
            &request,
            "node",
            None,
            CommandResult::CompletedPage {
                session_id: None,
                form: DataForm::new(FormType::Result),
                next_cursor: None,
                notes: Vec::new(),
            },
        );
        let Stanza::Iq(iq) = stanza else {
            panic!("an iq result");
        };
        let xmpp_parsers::iq::Iq::Result {
            payload: Some(command),
            ..
        } = *iq
        else {
            panic!("a result with a command payload");
        };
        assert_eq!(
            command.attr_ns(&minidom::rxml::Namespace::XML, "lang"),
            Some(RESPONSE_LANG)
        );
    }
}
