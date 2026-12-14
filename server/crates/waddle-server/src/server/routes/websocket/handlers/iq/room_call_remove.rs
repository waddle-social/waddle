//! XEP-0050 selection of one person, across all devices, on one live call.

use std::collections::BTreeMap;
use std::sync::Arc;

use jid::BareJid;
use tracing::warn;
use waddle_sfu::{AdminCallSite, Identity, LiveParticipant};
use waddle_xmpp::admin::NS_CALL_REMOVE;
use waddle_xmpp::commands::{Action, AllowedActions, Command, CommandContext, CommandResult, Note};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldOption, FieldType, FormType};
use waddle_xmpp::xep::xep0050::AdHocCommandCondition;
use waddle_xmpp::xep::xep0421::generate_occupant_id;
use waddle_xmpp::xep::xep_waddle_call_notice::NoticeCode;
use waddle_xmpp::XmppError;

use super::room_call_mute_all::{recheck_moderator, require_moderator, ModeratorNotice};
use crate::call_notices::CallNotices;
use crate::server::routes::websocket::WebSocketState;

const PARTICIPANT: &str = "participant";

pub(super) async fn register(state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(state);
    state
        .deps
        .protocol
        .command_registry
        .register(NS_CALL_REMOVE, "Remove from call", move |ctx| {
            let state = weak_state.clone();
            async move {
                let Some(state) = state.upgrade() else {
                    return CommandResult::Error(XmppError::internal_server_error(None));
                };
                execute(&state, ctx)
                    .await
                    .unwrap_or_else(CommandResult::Error)
            }
        })
        .await;
}

fn stale() -> XmppError {
    XmppError::item_not_found(Some(
        "The call or participant is no longer available.".into(),
    ))
}

fn submitted(command: &Command) -> Option<&str> {
    let form = command.form.as_ref()?;
    if form.form_type != FormType::Submit
        || form
            .form_type_value()
            .is_some_and(|kind| kind != NS_CALL_REMOVE)
    {
        return None;
    }
    let mut fields = form
        .fields
        .iter()
        .filter(|item| item.var.as_deref() == Some(PARTICIPANT));
    let [value] = fields.next()?.values.as_slice() else {
        return None;
    };
    fields.next().is_none().then_some(value.as_str())
}

async fn execute(state: &WebSocketState, ctx: CommandContext) -> Result<CommandResult, XmppError> {
    let room = ctx
        .iq
        .to()
        .filter(|jid| jid.resource().is_none() && jid.node().is_some())
        .map(|jid| jid.to_bare())
        .ok_or_else(stale)?;
    let requester = ctx
        .from
        .try_into_full()
        .map_err(|_| XmppError::forbidden(None))?;
    let selected =
        match ctx.command.action {
            None | Some(Action::Execute) => None,
            Some(Action::Complete) => Some(submitted(&ctx.command).ok_or_else(|| {
                XmppError::ad_hoc_command(AdHocCommandCondition::BadPayload, None)
            })?),
            _ => {
                return Err(XmppError::ad_hoc_command(
                    AdHocCommandCondition::BadAction,
                    None,
                ))
            }
        };
    let auth = require_moderator(state, &room, &requester, None).await?;
    let manager = state
        .deps
        .app_state
        .call_binding_manager()
        .ok_or_else(stale)?;
    let binding = manager
        .resolve_existing(&auth.binding.call_id)
        .await
        .map_err(|_| XmppError::service_unavailable(None))?
        .filter(|b| b.id == auth.binding.id)
        .ok_or_else(stale)?;
    let executor = manager
        .router()
        .teardown_executors()
        .for_binding(&binding.call_id, binding.id)
        .ok_or_else(stale)?;
    let inventory = executor
        .bound_room_snapshot(AdminCallSite::HostControl, &binding.call_id, binding.id)
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not list call participants for removal");
            XmppError::service_unavailable(None)
        })?;
    let current = recheck_moderator(state, &room, &requester, binding.id).await?;
    let mut people: BTreeMap<BareJid, Vec<LiveParticipant>> = BTreeMap::new();
    if let Some((_, occupancy)) = &inventory {
        for participant in &occupancy.waddle {
            let account = participant.identity.as_jid().to_bare();
            if participant.binding_id == Some(binding.id)
                && current.participants.contains_key(&account)
                && account != requester.to_bare()
            {
                people.entry(account).or_default().push(participant.clone());
            }
        }
    }
    // Never expose account addresses. Recreate choices on submit to reject
    // room reuse, nickname takeovers and participants promoted in the interim.
    let secret = &state.deps.occupant_id_secret;
    let selection = |account: &BareJid| {
        let occupant = generate_occupant_id(account, &room, secret);
        format!("{}:{occupant}", binding.id)
    };
    let Some(selected) = selected else {
        if people.is_empty() {
            return Ok(CommandResult::Completed {
                session_id: ctx.command.session_id,
                form: None,
                notes: vec![Note::info("There are no participants to remove.")],
            });
        }
        let mut field = Field::new(PARTICIPANT, FieldType::ListSingle)
            .with_label("Participant")
            .with_required();
        for account in people.keys() {
            let nick = current.participants.get(account).ok_or_else(stale)?;
            field = field.add_option(FieldOption::with_label(nick, selection(account)));
        }
        return Ok(CommandResult::Executing {
            session_id: ctx.command.session_id.unwrap_or_default(),
            form: DataForm::new(FormType::Form)
                .add_field(Field::form_type(NS_CALL_REMOVE))
                .add_field(field),
            actions: Some(AllowedActions::new(Action::Complete).with_complete()),
            notes: vec![],
        });
    };
    let (sid, _) = inventory.ok_or_else(stale)?;
    let (_, devices) = people
        .into_iter()
        .find(|(account, _)| selection(account) == selected)
        .ok_or_else(stale)?;
    let recipients: Vec<_> = devices
        .iter()
        .map(|d| d.identity.as_jid().clone())
        .collect();
    let committed = manager
        .record_host_removal(
            &binding,
            &Identity::from_jid(requester),
            secret,
            sid,
            devices,
        )
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not commit call removal");
            XmppError::internal_server_error(None)
        })?;
    if !committed {
        return Err(stale());
    }
    let text = format!(
        "{} removed you from this call. You can still chat in the room.",
        current.nick.as_str()
    );
    let notice = ModeratorNotice::personal(NoticeCode::removed_by_moderator(), current.nick, text);
    let notices = CallNotices::new(state);
    for recipient in recipients {
        if let Err(error) = notices.send_personal(&room, &recipient, &notice).await {
            warn!(%room, %error, "Could not deliver personal removal notice");
        }
    }
    Ok(CommandResult::Completed {
        session_id: ctx.command.session_id,
        form: None,
        notes: vec![Note::info(
            "Rejoining is blocked for this call. Disconnection requested.",
        )],
    })
}
