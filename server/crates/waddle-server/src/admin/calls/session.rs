use jid::BareJid;
use waddle_xmpp::commands::{Action, CommandContext, CommandRegistry, CommandResult};
use waddle_xmpp::XmppError;

use super::{audit_command, forbidden, owner_scope, owner_subject, unavailable};
use crate::audit_trail::{AuditResult, OwnerCallCommand, OwnerCallNode};
use crate::server::tenant_scope::TenantScope;
use crate::server::AppState;

pub(crate) async fn dispatch(
    registry: &CommandRegistry,
    state: &AppState,
    mut ctx: CommandContext,
) -> CommandResult {
    let Some(node) = OwnerCallNode::parse(&ctx.command.node) else {
        return CommandResult::Error(XmppError::item_not_found(None));
    };
    let account = ctx.from.to_bare();
    let Some(scope) = owner_scope(state, ctx.iq.to(), &account).await else {
        return CommandResult::Error(forbidden());
    };
    ctx.tenant_id = Some(scope.tenant.tenant_id().clone());
    let action = ctx.command.action.unwrap_or(Action::Execute);
    let result = registry.dispatch(ctx).await;

    // The registry handles cancellation and rejects invalid sessions before
    // a handler can audit them. Handler-owned prompts and submissions audit
    // their own transactions. BadAction follows the same path as session errors.
    let outcome = match &result {
        CommandResult::Canceled { .. } => AuditResult::Succeeded,
        CommandResult::Error(XmppError::AdHocCommand { .. }) => AuditResult::Refused,
        _ => return result,
    };
    match audit_action(state, &scope, account, node, action, outcome).await {
        Ok(()) => result,
        Err(error) => CommandResult::Error(error),
    }
}

async fn audit_action(
    state: &AppState,
    scope: &TenantScope,
    account: BareJid,
    node: OwnerCallNode,
    action: Action,
    outcome: AuditResult,
) -> Result<(), XmppError> {
    let actor = owner_subject(state, account)?;
    let runtime = state
        .tenant_runtime_for_scope(scope)
        .ok_or_else(unavailable)?;
    let services = runtime.own_services().ok_or_else(unavailable)?;
    audit_command(
        services.db.global(),
        actor,
        OwnerCallCommand::Action { node, action },
        outcome,
    )
    .await
}
