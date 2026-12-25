//! XEP-0215 on the call's mixer. Resolve the admitted resource at the tenant
//! that owns the address and answer from the provider bound to that call.

use jid::{FullJid, Jid};
use waddle_sfu::Identity;
use waddle_xmpp::protocol::handlers::extdisco::{answer_for_bound_sfu, charge_turn_request};
use waddle_xmpp::protocol::handlers::jingle::calls_mixer_jid;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::StanzaError;

use super::errors::{
    forbidden_iq_error, internal_server_error_iq_error, not_authorized_iq_error,
    service_unavailable_iq_error,
};
use super::{build_iq_error_xml_typed, IqConnState};
use crate::call_binding::RelayAdmission;
use crate::server::routes::websocket::frame::ResponseBatch;
use crate::server::routes::websocket::tenancy::TenantContext;
use crate::server::routes::websocket::{iq_to_xml, WebSocketState};

pub(super) async fn answer(
    iq: &Iq,
    sender: Option<&FullJid>,
    owner: &TenantContext,
    state: &WebSocketState,
    conn_state: &IqConnState<'_>,
) -> ResponseBatch {
    let reply = match issue(iq, sender, owner, state, conn_state).await {
        Ok(reply) => iq_to_xml(reply),
        Err(error) => build_iq_error_xml_typed(
            iq.id(),
            iq.to().map(Jid::as_str),
            iq.from().map(Jid::as_str),
            *error,
        ),
    };
    vec![reply].into()
}

async fn issue(
    iq: &Iq,
    sender: Option<&FullJid>,
    owner: &TenantContext,
    state: &WebSocketState,
    conn_state: &IqConnState<'_>,
) -> Result<Iq, Box<StanzaError>> {
    if iq.to() != Some(&Jid::from(calls_mixer_jid(owner.domain()))) {
        return Err(service_unavailable_iq_error("Service unavailable at this address.").into());
    }
    let sender =
        sender.ok_or_else(|| Box::new(not_authorized_iq_error("Authentication required.")))?;
    charge_turn_request(&state.deps.protocol.turn_credential_rate_limit, sender)?;

    let unavailable = || Box::new(service_unavailable_iq_error("TURN service unavailable"));
    let runtime = state
        .deps
        .app_state
        .tenant_runtime(owner.tenant_id())
        .ok_or_else(unavailable)?;
    let services = runtime.own_services().ok_or_else(unavailable)?;
    let manager = state
        .deps
        .app_state
        .call_binding_manager()
        .ok_or_else(unavailable)?;
    let router = manager.router();
    let identity = Identity::from_jid(sender.clone());
    // The registry drops a resource as soon as it hangs up, leaves or is
    // displaced, and is filled again from the SFU after a restart. A 1:1
    // caller is admitted at once but may join only after the accept.
    let may_join = |admission: &RelayAdmission| {
        router
            .with_binding_service(&admission.call, admission.binding, |sfu| {
                sfu.may_join_media(&admission.call, &identity)
            })
            .unwrap_or(false)
    };
    let RelayAdmission { call, binding } = services
        .call_bindings
        .relay_admissions(sender)
        .await
        .map_err(|error| {
            tracing::error!(%error, "call relay admission lookup failed");
            Box::new(internal_server_error_iq_error(
                "Call admission lookup failed.",
            ))
        })?
        .into_iter()
        .find(may_join)
        .ok_or_else(|| {
            Box::new(forbidden_iq_error(
                "No active call admission at this mixer.",
            ))
        })?;
    let permit = conn_state.registry_owner.and_then(|owner| {
        state
            .deps
            .protocol
            .connection_registry
            .local_binding_permit_if_owner(sender, owner)
    });
    router
        .with_binding_service(&call, binding, |sfu| {
            permit
                .and_then(|permit| {
                    permit.start_if_current(|| answer_for_bound_sfu(iq, sender, sfu.as_ref()))
                })
                .ok_or_else(|| {
                    Box::new(forbidden_iq_error(
                        "Resource binding changed before relay discovery.",
                    ))
                })
        })
        .ok_or_else(unavailable)?
}
