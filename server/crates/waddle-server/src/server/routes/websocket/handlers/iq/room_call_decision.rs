//! XEP-0050 decisions for people waiting to join a room call.

use std::sync::Arc;

use tracing::warn;
use uuid::Uuid;
use waddle_xmpp::admin::{NS_CALL_ADMIT, NS_CALL_DENY};
use waddle_xmpp::commands::{CommandContext, CommandResult, Note};
use waddle_xmpp::xep::xep0004::{Field, FieldOption, FieldType};
use waddle_xmpp::{StanzaErrorCondition, XmppError};

use super::room_call_mute_all::{command_missing, recheck_moderator, require_moderator};
use super::room_call_selection::{prompt, selection};
use crate::call_waiting_room::moderation::{Decision, Outcome, Request, Selection, SelectionScope};
use crate::server::routes::websocket::WebSocketState;

const PERSON: &str = "person";

pub(super) async fn register(state: &Arc<WebSocketState>) {
    let registry = &state.deps.protocol.command_registry;
    for (node, name, outcome) in [
        (NS_CALL_ADMIT, "Admit to call", Outcome::Admit),
        (NS_CALL_DENY, "Deny entry to call", Outcome::Deny),
    ] {
        let state = Arc::downgrade(state);
        let key = Uuid::new_v4();
        registry
            .register(node, name, move |ctx| {
                let state = state.clone();
                async move {
                    let Some(state) = state.upgrade() else {
                        return CommandResult::Error(XmppError::internal_server_error(None));
                    };
                    execute(state, ctx, outcome, key)
                        .await
                        .unwrap_or_else(CommandResult::Error)
                }
            })
            .await;
    }
}

async fn execute(
    state: Arc<WebSocketState>,
    ctx: CommandContext,
    outcome: Outcome,
    key: Uuid,
) -> Result<CommandResult, XmppError> {
    let room = ctx
        .iq
        .to()
        .filter(|jid| jid.resource().is_none() && jid.node().is_some())
        .map(|jid| jid.to_bare())
        .ok_or_else(command_missing)?;
    let requester = ctx
        .from
        .try_into_full()
        .map_err(|_| XmppError::forbidden(None))?;
    let selected = selection(&ctx.command, PERSON)?;
    let host = require_moderator(&state, &room, &requester, None)
        .await
        .map_err(hide_moderator_refusal)?;
    let manager = state
        .deps
        .app_state
        .call_binding_manager()
        .cloned()
        .ok_or_else(command_missing)?;
    let session = ctx
        .command
        .session_id
        .as_deref()
        .and_then(|id| id.parse().ok())
        .ok_or_else(command_missing)?;
    let scope = SelectionScope::new(state.deps.occupant_id_secret.clone(), key, session)
        .map_err(|_| XmppError::internal_server_error(None))?;
    let Some(selected) = selected else {
        let choices = manager
            .waiting_choices(&host.binding, &room, &scope)
            .await
            .map_err(|error| {
                warn!(%room, %error, "Could not list waiting people");
                XmppError::service_unavailable(None)
            })?;
        if choices.is_empty() {
            return Err(command_missing());
        }
        recheck_moderator(&state, &room, &requester, host.binding.id)
            .await
            .map_err(hide_moderator_refusal)?;
        let mut field = Field::new(PERSON, FieldType::ListSingle)
            .with_label("Person")
            .with_required();
        for (account, selection) in choices {
            field = field.add_option(FieldOption::with_label(
                account.as_str(),
                selection.to_string(),
            ));
        }
        return Ok(prompt(ctx.command, field));
    };
    let selected: Selection = selected.parse().map_err(|_| stale())?;
    let host = recheck_moderator(&state, &room, &requester, host.binding.id)
        .await
        .map_err(hide_moderator_refusal)?;
    let decision = manager
        .answer_wait(
            host.binding,
            requester,
            Request {
                selection: selected,
                outcome,
                scope,
            },
            &state,
        )
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not commit waiting-room answer");
            XmppError::internal_server_error(None)
        })?;

    match decision {
        Decision::Missing => Err(stale()),
        Decision::Locked => Err(XmppError::forbidden(Some(
            "The call is locked. Unlock it to admit people.".into(),
        ))),
        Decision::Answered {
            device: _device,
            outcome,
        } => Ok(CommandResult::Completed {
            session_id: ctx.command.session_id,
            form: None,
            notes: vec![Note::info(match outcome {
                Outcome::Admit => "The person was admitted.",
                Outcome::Deny => "The person was denied entry.",
            })],
        }),
    }
}

fn stale() -> XmppError {
    XmppError::item_not_found(Some(
        "This person is no longer waiting or cannot be admitted.".into(),
    ))
}

fn hide_moderator_refusal(error: XmppError) -> XmppError {
    match error {
        XmppError::Stanza {
            condition: StanzaErrorCondition::Forbidden,
            ..
        } => command_missing(),
        other => other,
    }
}
