//! XEP-0050 command by which a moderator raises the waiting-room level of
//! one live call (#3336). The raise ends with the call; nothing lowers it.

use std::sync::Arc;

use tracing::warn;
use waddle_sfu::{CallBindingId, Identity};
use waddle_xmpp::admin::NS_CALL_WAITING_ROOM;
use waddle_xmpp::commands::{Action, AllowedActions, Command, CommandContext, CommandResult, Note};
use waddle_xmpp::muc::WaitingRoomLevel;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::xep::xep0050::AdHocCommandCondition;
use waddle_xmpp::XmppError;

use super::room_call_mute_all::{command_missing, recheck_moderator, require_moderator};
use crate::call_binding::{CallBinding, CallWaitingRoom, WaitingRoomRaise};
use crate::call_binding_runtime::CallBindingManager;
use crate::server::routes::websocket::WebSocketState;

/// The call the form was made for, so that a submission never reaches the
/// room's next call.
const CALL: &str = "call";
const LEVEL: &str = "level";

const NOT_ACTIVE: &str = "The waiting room is not active yet, so nobody is held.";

pub(super) async fn register(state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(state);
    state
        .deps
        .protocol
        .command_registry
        .register(
            NS_CALL_WAITING_ROOM,
            "Raise call waiting room (not active yet)",
            move |ctx| {
                let state = weak_state.clone();
                async move {
                    let Some(state) = state.upgrade() else {
                        return CommandResult::Error(XmppError::internal_server_error(None));
                    };
                    execute(&state, ctx)
                        .await
                        .unwrap_or_else(CommandResult::Error)
                }
            },
        )
        .await;
}

async fn execute(state: &WebSocketState, ctx: CommandContext) -> Result<CommandResult, XmppError> {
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
    let manager = state
        .deps
        .app_state
        .call_binding_manager()
        .ok_or_else(command_missing)?;
    let (call, level) = match ctx.command.action {
        None | Some(Action::Execute) => {
            let host = require_moderator(state, &room, &requester, None).await?;
            return offer(manager, &host.binding, ctx.command.session_id).await;
        }
        Some(Action::Complete) => submitted(&ctx.command)
            .ok_or_else(|| XmppError::ad_hoc_command(AdHocCommandCondition::BadPayload, None))?,
        _ => {
            return Err(XmppError::ad_hoc_command(
                AdHocCommandCondition::BadAction,
                None,
            ))
        }
    };
    let host = recheck_moderator(state, &room, &requester, call).await?;
    let outcome = manager
        .raise_waiting_room(
            &host.binding,
            &Identity::from_jid(requester),
            &state.deps.occupant_id_secret,
            level,
        )
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not raise the call's waiting-room level");
            XmppError::internal_server_error(None)
        })?;
    match outcome {
        // Another moderator may have raised it to this level since the form
        // was made. Nothing more is recorded.
        WaitingRoomRaise::Raised | WaitingRoomRaise::AlreadyThere => Ok(CommandResult::Completed {
            session_id: ctx.command.session_id,
            form: None,
            notes: vec![Note::info(format!(
                "Level recorded for this call. {NOT_ACTIVE}"
            ))],
        }),
        WaitingRoomRaise::Below => Err(XmppError::not_acceptable(Some(
            "The level for a call can only be raised.".to_owned(),
        ))),
        WaitingRoomRaise::CallEnded | WaitingRoomRaise::RoomNotOnRecord => Err(command_missing()),
    }
}

/// The levels above the one in force for `binding`.
async fn offer(
    manager: &CallBindingManager,
    binding: &CallBinding,
    session_id: Option<String>,
) -> Result<CommandResult, XmppError> {
    let current = manager.waiting_room(binding).await.map_err(|error| {
        warn!(call_id = %binding.call_id, %error, "Could not read the call's waiting-room level");
        XmppError::internal_server_error(None)
    })?;
    let CallWaitingRoom::Level(current) = current else {
        return Err(command_missing());
    };
    let mut higher = WaitingRoomLevel::ALL
        .into_iter()
        .filter(|level| *level > current)
        .peekable();
    if higher.peek().is_none() {
        return Err(command_missing());
    }
    let level = higher.fold(
        Field::new(LEVEL, FieldType::ListSingle)
            .with_label("Who waits")
            .with_required(),
        |field, level| field.add_option(level.option()),
    );
    Ok(CommandResult::Executing {
        session_id: session_id.unwrap_or_default(),
        form: DataForm::new(FormType::Form)
            .add_instructions(format!(
                "Raise the waiting room for this call only. {NOT_ACTIVE}"
            ))
            .add_field(Field::form_type(NS_CALL_WAITING_ROOM))
            .add_field(Field::hidden(CALL, binding.id.to_string()))
            .add_field(level),
        actions: Some(AllowedActions::new(Action::Complete).with_complete()),
        notes: vec![],
    })
}

fn submitted(command: &Command) -> Option<(CallBindingId, WaitingRoomLevel)> {
    let form = command.form.as_ref()?;
    if form.form_type != FormType::Submit
        || form
            .form_type_value()
            .is_some_and(|kind| kind != NS_CALL_WAITING_ROOM)
    {
        return None;
    }
    let only = |var: &str| {
        let mut fields = form
            .fields
            .iter()
            .filter(|field| field.var.as_deref() == Some(var));
        match (fields.next()?.values.as_slice(), fields.next()) {
            ([value], None) => Some(value.as_str()),
            _ => None,
        }
    };
    let call = uuid::Uuid::parse_str(only(CALL)?).ok()?;
    Some((CallBindingId::from_uuid(call), only(LEVEL)?.parse().ok()?))
}
