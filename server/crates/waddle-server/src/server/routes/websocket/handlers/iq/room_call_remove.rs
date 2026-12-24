//! XEP-0050 selection of one person, across all devices, on one live call.

use std::collections::BTreeMap;
use std::sync::Arc;

use jid::BareJid;
use tracing::warn;
use waddle_sfu::{AdminCallSite, Identity, LiveParticipant};
use waddle_xmpp::admin::NS_CALL_REMOVE;
use waddle_xmpp::commands::{CommandContext, CommandResult, Note};
use waddle_xmpp::xep::xep0004::{Field, FieldOption, FieldType};
use waddle_xmpp::xep::xep0421::generate_occupant_id;
use waddle_xmpp::xep::xep_waddle_call_notice::NoticeCode;
use waddle_xmpp::XmppError;

use super::room_call_mute_all::{recheck_moderator, require_moderator, ModeratorNotice};
use super::room_call_selection::{prompt, selection};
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
    let selected = selection(&ctx.command, PARTICIPANT)?;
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
        return Ok(prompt(ctx.command, field));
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
