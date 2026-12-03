use super::WebSocketState;
use crate::server::routes::interpret::effects::ImmediateSink;
use crate::server::routes::interpret::DeliveryExecutionContext;
use crate::server::routes::interpret::Deps;

impl crate::ingress::RecoveryEnvironment for WebSocketState {
    fn recovery_deps(&self) -> Deps<'_> {
        build_interpret_deps(self, None)
    }
}

/// The per-tenant stores (archive, inbox, blocklist, pending delivery, room
/// registry) are left unset: a path resolves the store of the tenant its
/// account or room is at through [`Deps::mam_of`] and its siblings, never
/// one deployment-wide handle (ADR-0022).
///
/// Build the [`crate::server::routes::interpret::Deps`] view a
/// per-connection main loop needs to resolve recipient-pass outbound
/// events. Centralized so the deps shape stays in sync with the IQ
/// flow's callsite — both go through the same `interpret()`.
///
/// `authenticated_principal` is threaded through so the
/// [`OutboundEvent::DispatchToRoom`] bridge arm can preserve the
/// legacy managed-room owner check (announcements room admits server
/// owners only). Without it the dispatcher path's owner override
/// would always fail. The recipient-pass path the main loop drives
/// passes the connection's own session here.
pub(crate) fn build_interpret_deps<'a>(
    state: &'a WebSocketState,
    authenticated_principal: Option<super::ResolvedPrincipal<'a>>,
) -> Deps<'a> {
    Deps {
        dispatch_probe_budget: None,
        ingress_delivery_uow: None,
        ingress_delivery_stop: None,
        #[cfg(test)]
        unwired: &[],
        delivery_execution_context: DeliveryExecutionContext::Live,
        connection_registry: &state.deps.protocol.connection_registry,
        user_registry: Some(&state.deps.protocol.user_registry),
        sm_session_registry: Some(&state.deps.protocol.sm_session_registry),
        mam_storage: None,
        inbox_storage: None,
        extensions: Some(&state.deps.protocol.extensions),
        room_registry: None,
        web_socket_state: Some(state),
        authenticated_principal,
        local_domain: state.deps.auth_state.xmpp_domain.as_str(),
        blocking_storage: None,
        message_dispatcher: Some(&state.deps.protocol.dispatcher),
        pending_delivery_storage: None,
        ordered_relay_origin: None,
        sfu: state.deps.protocol.sfu.as_deref(),
        ingress_effect_capture: None,
        direct_route_identity: None,
        host_sender: None,
        host_copy_consumer: None,
        ingress_append_context: None,
        effects: &ImmediateSink,
    }
}
