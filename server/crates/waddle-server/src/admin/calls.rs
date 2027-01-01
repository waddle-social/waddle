//! Tenant owner and deployment operator XEP-0050 commands on the tenant's domain JID.

mod audit;
mod end;
mod inventory;
mod session;

pub(crate) use session::dispatch;

use std::sync::Arc;

use jid::{BareJid, FullJid, Jid};
use waddle_xmpp::admin::{
    NS_ADMIN_AUDIT_EXPORT, NS_ADMIN_AUDIT_LIST, NS_ADMIN_CALLS_END, NS_ADMIN_CALLS_END_ALL,
    NS_ADMIN_CALLS_LIST,
};
use waddle_xmpp::commands::{CommandContext, CommandRegistry, CommandResult, Note};
use waddle_xmpp::XmppError;

use crate::audit_trail::{AccountSubject, AuditResult, CallAdmin, OwnerCallCommand, OwnerCallNode};
use crate::call_binding::CallBindingStore;
use crate::call_binding_authority::CallBindingAuthorityError;
use crate::db::{write_settled, Database, Settle};
use crate::server::tenant_scope::TenantScope;
use crate::server::AppState;

pub(crate) fn is_call_admin_command(node: &str) -> bool {
    OwnerCallNode::parse(node).is_some()
}

fn forbidden() -> XmppError {
    XmppError::forbidden(Some(
        "Call administration requires a tenant owner or deployment operator".into(),
    ))
}

/// Only the call and audit nodes use this grant. An operator who also owns the
/// target tenant acts under their deployment identity for these commands.
async fn authorize(
    state: &AppState,
    to: Option<&Jid>,
    caller: BareJid,
) -> Option<(TenantScope, CallAdmin)> {
    if to.is_some_and(|jid| jid.node().is_some() || jid.resource().is_some()) {
        return None;
    }
    let scope = state.tenant_scope_for_command(to, &caller)?;
    let actor = if let Some(id) = state.deployment_operator(&caller).await {
        CallAdmin::DeploymentOperator(id)
    } else {
        if !super::is_tenant_community_owner(state, &scope, &caller).await {
            return None;
        }
        let home = state.tenant_scope_for_account(&caller)?;
        CallAdmin::TenantOwner(AccountSubject {
            account: caller,
            tenant: home.tenant.tenant_id().clone(),
            room_occupant: None,
        })
    };
    Some((scope, actor))
}

pub(crate) async fn can_discover(
    state: &AppState,
    to: Option<&Jid>,
    requester: Option<&FullJid>,
) -> bool {
    match requester {
        Some(jid) => authorize(state, to, jid.to_bare()).await.is_some(),
        None => false,
    }
}

pub(crate) async fn register(registry: &CommandRegistry, state: Arc<AppState>) {
    for (node, name) in [
        (NS_ADMIN_AUDIT_LIST, "Admin · Read the call audit trail"),
        (NS_ADMIN_AUDIT_EXPORT, "Admin · Export the call audit trail"),
        (NS_ADMIN_CALLS_LIST, "Admin · List live calls"),
        (NS_ADMIN_CALLS_END, "Admin · End a live call"),
        (NS_ADMIN_CALLS_END_ALL, "Admin · End all live calls"),
    ] {
        let state = Arc::clone(&state);
        registry
            .register(node, name, move |ctx| {
                let state = Arc::clone(&state);
                async move {
                    match handle(ctx, &state).await {
                        Ok(result) => result,
                        Err(error) => CommandResult::Error(error),
                    }
                }
            })
            .await;
    }
}

async fn handle(ctx: CommandContext, state: &AppState) -> Result<CommandResult, XmppError> {
    let (scope, actor) = authorize(state, ctx.iq.to(), ctx.from.to_bare())
        .await
        .filter(|(scope, _)| ctx.tenant_id.as_ref() == Some(scope.tenant.tenant_id()))
        .ok_or_else(forbidden)?;
    let runtime = state
        .tenant_runtime_for_scope(&scope)
        .ok_or_else(unavailable)?;
    let services = runtime.own_services().ok_or_else(unavailable)?;
    let db = services.db.global();
    match ctx.command.node.as_str() {
        NS_ADMIN_AUDIT_LIST | NS_ADMIN_AUDIT_EXPORT => audit::handle(&ctx.command, db, actor).await,
        NS_ADMIN_CALLS_LIST => list(state, &scope, db, actor).await,
        NS_ADMIN_CALLS_END | NS_ADMIN_CALLS_END_ALL => end::handle(&ctx.command, db, actor).await,
        _ => Err(XmppError::item_not_found(None)),
    }
}

async fn audit_command(
    db: &Database,
    actor: CallAdmin,
    event: OwnerCallCommand<'static>,
    result: AuditResult,
) -> Result<(), XmppError> {
    db.write(move |tx| {
        event.append(tx, crate::time::now_ms(), actor, result)?;
        Ok::<_, CallBindingAuthorityError>(())
    })
    .await
    .map_err(storage_error)
}

fn storage_error(error: CallBindingAuthorityError) -> XmppError {
    tracing::warn!(%error, "live call command failed");
    unavailable()
}

async fn list(
    state: &AppState,
    scope: &TenantScope,
    db: &Database,
    actor: CallAdmin,
) -> Result<CommandResult, XmppError> {
    let tenant = state
        .active_tenant_at_account_domain(scope.tenant.as_str())
        .ok_or_else(unavailable)?;
    let (calls, room_slots) = write_settled::<_, CallBindingAuthorityError, _>(db, move |tx| {
        let now_ms = crate::time::now_ms();
        let calls = inventory::live_calls(tx)?;
        let room_slots = CallBindingStore::room_slots_taken(tx, now_ms)?;
        OwnerCallCommand::List {
            live_count: calls.len(),
        }
        .append(tx, now_ms, actor, AuditResult::Succeeded)?;
        Ok(Settle::Commit((calls, room_slots)))
    })
    .await
    .map_err(|error| {
        tracing::warn!(%error, "could not list live tenant calls");
        unavailable()
    })?;
    let limits = state
        .call_binding_manager()
        .map_or(tenant.calls, |manager| manager.calls_policy(&tenant));
    let settings = state
        .tenant_resolver
        .call_settings(scope.tenant.tenant_id());
    let notes = vec![
        quota_note("Rooms", room_slots, Some(limits.max_concurrent_rooms)),
        quota_note(
            "Recordings",
            0,
            settings.as_ref().map(|s| s.max_concurrent_recordings),
        ),
        quota_note(
            "Captioned calls",
            0,
            settings.as_ref().map(|s| s.max_concurrent_captioned_calls),
        ),
    ];
    Ok(CommandResult::Completed {
        session_id: None,
        form: Some(inventory::result_form(calls)),
        notes,
    })
}

fn quota_note(label: &str, used: u64, limit: Option<Option<u32>>) -> Note {
    let limit = match limit {
        Some(Some(limit)) => limit.to_string(),
        Some(None) => "unlimited".to_owned(),
        None => "unavailable".to_owned(),
    };
    Note::info(format!("{label}: {used} / {limit}"))
}

fn unavailable() -> XmppError {
    XmppError::internal_server_error(Some("Tenant call storage is unavailable".into()))
}
