//! Single-stage XEP-0050 lock and unlock of a live room call.

use std::sync::Arc;

use tracing::warn;
use waddle_sfu::{AdminCallSite, Identity};
use waddle_xmpp::admin::{NS_CALL_LOCK, NS_CALL_UNLOCK};
use waddle_xmpp::commands::{CommandContext, CommandResult, Note};
use waddle_xmpp::xep::xep0050::{Action, AdHocCommandCondition};
use waddle_xmpp::XmppError;

use super::room_call_mute_all::{command_missing, recheck_moderator, require_moderator};
use crate::call_binding::CallBinding;
use crate::call_binding_runtime::CallBindingManager;
use crate::server::routes::websocket::WebSocketState;

pub(super) async fn register(state: &Arc<WebSocketState>) {
    for (node, name) in [(NS_CALL_LOCK, "Lock call"), (NS_CALL_UNLOCK, "Unlock call")] {
        let weak_state = Arc::downgrade(state);
        state
            .deps
            .protocol
            .command_registry
            .register(node, name, move |ctx| {
                let state = weak_state.clone();
                async move {
                    let Some(state) = state.upgrade() else {
                        return CommandResult::Error(XmppError::internal_server_error(None));
                    };
                    match execute(&state, ctx).await {
                        Ok(note) => CommandResult::Completed {
                            session_id: None,
                            form: None,
                            notes: vec![note],
                        },
                        Err(error) => CommandResult::Error(error),
                    }
                }
            })
            .await;
    }
}

async fn execute(state: &WebSocketState, ctx: CommandContext) -> Result<Note, XmppError> {
    if ctx
        .command
        .action
        .is_some_and(|action| action != Action::Execute)
    {
        return Err(XmppError::ad_hoc_command(
            AdHocCommandCondition::BadAction,
            None,
        ));
    }
    if ctx.command.form.is_some() {
        return Err(XmppError::ad_hoc_command(
            AdHocCommandCondition::BadPayload,
            None,
        ));
    }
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
    let seen = require_moderator(state, &room, &requester, None).await?;
    let host = recheck_moderator(state, &room, &requester, seen.binding.id).await?;
    let locked = ctx.command.node == NS_CALL_LOCK;
    let present = if locked {
        present(manager, &host.binding).await
    } else {
        Vec::new()
    };
    let changed = manager
        .record_host_lock(
            &host.binding,
            &Identity::from_jid(requester),
            &state.deps.occupant_id_secret,
            locked,
            present,
        )
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not commit call lock");
            XmppError::internal_server_error(None)
        })?;
    // Another moderator already made this change, or the call ended.
    if !changed {
        return Err(command_missing());
    }
    Ok(Note::info(if locked {
        "Call locked."
    } else {
        "Call unlocked."
    }))
}

/// Who the SFU reports in the call. The audit trail can lag a lost join
/// report, and nobody in the call may be locked out of it. A failed
/// read leaves the audit trail's own list.
async fn present(manager: &CallBindingManager, binding: &CallBinding) -> Vec<Identity> {
    let Some(executor) = manager
        .router()
        .teardown_executors()
        .for_binding(&binding.call_id, binding.id)
    else {
        return Vec::new();
    };
    match executor
        .bound_room_snapshot(AdminCallSite::HostControl, &binding.call_id, binding.id)
        .await
    {
        Ok(Some((_, occupancy))) => occupancy
            .waddle
            .into_iter()
            .filter(|participant| participant.binding_id == Some(binding.id))
            .map(|participant| participant.identity)
            .collect(),
        Ok(None) => Vec::new(),
        Err(error) => {
            warn!(call_id = %binding.call_id, %error, "Could not list call participants for lock");
            Vec::new()
        }
    }
}
