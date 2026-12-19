use super::super::HOME_FEDERATION_FEATURE;
use super::{
    administered_tenants_for_requester, build_disco_info_response,
    build_disco_info_response_with_extensions, build_server_info_form, command_name_by_boundary,
    extension_features_for_disco, item_not_found_iq_error, server_affiliation_for_requester,
    CommandBoundary, DiscoInfoRequest, DiscoInfoResponse, Feature, Identity, WebSocketState,
    DATA_FORMS_NS, NODE_COMMANDS,
};
use crate::server::routes::websocket::ResolvedPrincipal;
use waddle_xmpp_core::meeting::VISITORS_FEATURE;

pub(super) async fn handle_command_disco_info<'a>(
    req: &'a DiscoInfoRequest<'a>,
    state: &WebSocketState,
) -> Option<DiscoInfoResponse<'a>> {
    if req.target_to == Some(req.domain) && req.node == Some(NODE_COMMANDS) {
        let identities = vec![Identity::command_list(Some("Ad-Hoc Commands"))];
        let features = vec![
            Feature::disco_info(),
            Feature::disco_items(),
            Feature::commands(),
        ];
        let response =
            build_disco_info_response(req.request_iq, &identities, &features, Some(NODE_COMMANDS));
        return Some(DiscoInfoResponse::iq(response));
    }

    if req.target_to == Some(req.domain) {
        if let Some(node) = req.node {
            if crate::admin::calls::is_call_admin_command(node)
                && !crate::admin::calls::can_discover(
                    &state.deps.app_state,
                    req.request_iq.to(),
                    req.requester,
                )
                .await
            {
                return None;
            }
            let commands = state.deps.protocol.command_registry.list_commands().await;
            if let Some(name) = command_name_by_boundary(&commands, node, CommandBoundary::Server) {
                let identities = vec![Identity::automation(Some(name))];
                let features = vec![
                    Feature::disco_info(),
                    Feature::commands(),
                    Feature::new(DATA_FORMS_NS),
                ];
                let response =
                    build_disco_info_response(req.request_iq, &identities, &features, Some(node));
                return Some(DiscoInfoResponse::iq(response));
            }
        }
    }

    None
}

pub(super) async fn handle_server_disco_info<'a>(
    req: &'a DiscoInfoRequest<'a>,
    state: &WebSocketState,
    principal: Option<ResolvedPrincipal<'_>>,
) -> DiscoInfoResponse<'a> {
    // XEP-0030 §3.1: a `node` the entity does not know is `item-not-found`.
    // Every node the server answers for (ad-hoc command nodes) is answered by
    // `handle_command_disco_info` before this fallback runs, so a node that
    // reaches here is unknown and must not receive the root answer.
    if req.node.is_some() {
        return DiscoInfoResponse::error(
            req.id,
            req.response_from,
            req.response_to,
            item_not_found_iq_error("Unknown disco#info node."),
        );
    }

    // Disco info on server. Source the canonical feature catalogue
    // from `waddle-xmpp-core::disco::info::server_features()` so the
    // rich-message XEPs (corrections, retractions, reactions,
    // references, stanza-ids, etc.) declared there stay discoverable
    // here without drift between the two lists. Server-instance
    // additions (Spaces, jabber:iq:search) are appended below,
    // and dynamic extension namespaces extend further still.
    // XEP-0223 §Determining Support: the server domain's disco#info MUST carry
    // the pubsub/pep identity and the publish-options feature.
    // The identity name is the tenant's own `displayName`; clients show the
    // domain alone when it has none, never the software name.
    let server_name = state
        .tenant_for_domain(req.domain)
        .and_then(|tenant| tenant.display_name().map(str::to_owned));
    let identities = vec![
        Identity::server(server_name.as_deref()),
        waddle_xmpp::pubsub::build_pep_identity(),
    ];
    let mut features = waddle_xmpp::disco::info::server_features();
    features.push(Feature::pubsub_publish_options());
    features.push(Feature::new("jabber:iq:search"));
    if req.node.is_none()
        && req.target_to.unwrap_or(req.domain) == req.domain
        && (state.deps.remote_route.supports_client_federation()
            || crate::server::routes::websocket::co_hosted::federates(state, req.domain))
    {
        features.push(Feature::new(HOME_FEDERATION_FEATURE));
    }
    // Whether an event's dedicated room can take someone by address: this
    // process hosts another tenant and this one lets visitors in. Which
    // tenants those are is theirs to tell.
    if crate::server::routes::websocket::co_hosted::takes_visitors(state, req.domain) {
        features.push(Feature::new(VISITORS_FEATURE));
    }
    features.extend(extension_features_for_disco(state, req.domain));
    // Advertise XMPP-native A/V calling only when this tenant offers calls:
    // they are on for it and it has an SFU to use (ADR-0023 decision 4).
    // Lying about features that have no behavior is the lesson we took
    // from PR #243.
    if state.serves_calls(req.domain) {
        features.extend(waddle_xmpp::disco::info::call_features());
    }
    let role = server_affiliation_for_requester(state, principal, req.domain).await;
    let administered = administered_tenants_for_requester(state, principal, req.domain).await;
    let response = match build_server_info_form(role, &administered) {
        Some(form) => build_disco_info_response_with_extensions(
            req.request_iq,
            &identities,
            &features,
            None,
            &[form],
        ),
        None => build_disco_info_response(req.request_iq, &identities, &features, None),
    };
    DiscoInfoResponse::iq(response)
}
