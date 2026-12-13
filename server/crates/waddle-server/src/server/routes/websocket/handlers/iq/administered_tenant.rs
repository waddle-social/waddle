//! Service discovery of another tenant of this process, for the accounts
//! that administer it.
//!
//! A tenant's configured `admins` may name an account of another tenant this
//! server hosts. Such an administrator addresses the tenant it administers by
//! its server JID: its `disco#info` carries the `waddle#server_affiliation`
//! field that drives the chat client's `canManageCommunity`, and its
//! `disco#items` lists the commands that administer it. Deployment operators
//! without ownership may discover only the call administration commands.
//! Any other stanza for
//! another tenant's domain stays refused at the boundary between tenants, and
//! so does this one for a session that does not administer that tenant: the
//! answer then does not differ from the refusal of any other request for it.
//!
//! The session's authenticated JID decides who asks, never an address a
//! stanza claims.

use super::disco_info::administered_tenant_disco_info;
use super::disco_items::administered_tenant_command_items;
use super::{ConnectionPhase, Session, WebSocketState, NODE_COMMANDS};
use crate::server::routes::websocket::frame::ResponseBatch;
use crate::server::routes::websocket::tenancy::TenantContext;

const DISCO_INFO_NS: &str = "http://jabber.org/protocol/disco#info";
const DISCO_ITEMS_NS: &str = "http://jabber.org/protocol/disco#items";

/// The answer to a `disco#info` or `disco#items` get addressed to the bare
/// server JID of another tenant of this process, when the session's
/// authenticated account administers that tenant. `None` for every other
/// stanza, which the caller handles as before.
pub(super) async fn answer(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    phase: &ConnectionPhase,
    session_domain: &str,
    authenticated_session: Option<&Session>,
) -> Option<ResponseBatch> {
    let xmpp_parsers::iq::Iq::Get { payload, .. } = iq else {
        return None;
    };
    let payload_ns = payload.ns();
    if payload_ns != DISCO_INFO_NS && payload_ns != DISCO_ITEMS_NS {
        return None;
    }
    let to = iq.to()?;
    if to.resource().is_some() || to.node().is_some() || to.domain().as_str() == session_domain {
        return None;
    }
    let sender = phase.bound_jid()?;
    let app_state = &state.deps.app_state;
    let resolved = app_state.active_tenant_at_account_domain(to.domain().as_str())?;
    let scope = app_state.tenant_scope(&resolved);
    let account = sender.to_bare();
    let owner = crate::admin::is_tenant_community_owner(app_state, &scope, &account).await;
    if !owner {
        let node = payload.attr("node")?;
        if !(node == NODE_COMMANDS
            || (payload_ns == DISCO_INFO_NS && crate::admin::calls::is_call_admin_command(node)))
        {
            return None;
        }
        app_state.deployment_operator(&account).await?;
    }
    let tenant: TenantContext = state.tenant_for_domain(to.domain().as_str())?;
    let frames = if payload_ns == DISCO_INFO_NS {
        administered_tenant_disco_info(iq, state, phase, &tenant, authenticated_session).await
    } else {
        administered_tenant_command_items(iq, state, tenant.domain(), owner).await?
    };
    Some(ResponseBatch::from_frames(frames))
}
