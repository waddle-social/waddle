use super::super::extension_forms::extension_namespace_feature;
use super::{
    build_disco_info_response, build_disco_info_response_with_extensions, command_name_by_boundary,
    extension_command_metadata_form, extension_features_for_disco, extension_route_disco_node,
    extension_route_metadata_form, item_not_found_iq_error, CommandBoundary, DiscoInfoRequest,
    DiscoInfoResponse, Feature, Identity, WebSocketState, DATA_FORMS_NS,
    EXTENSION_COMMAND_FORM_TYPE, EXTENSION_ROUTE_FORM_TYPE, NODE_COMMANDS,
};

pub(super) async fn handle_extensions_disco_info<'a>(
    req: &'a DiscoInfoRequest<'a>,
    state: &WebSocketState,
) -> Option<DiscoInfoResponse<'a>> {
    if req.target_to != Some(req.extensions_domain) {
        return handle_extension_bot_disco_info(req, state);
    }

    if req.node == Some(NODE_COMMANDS) {
        let identities = vec![Identity::command_list(Some("Extension Commands"))];
        let features = vec![
            Feature::disco_info(),
            Feature::disco_items(),
            Feature::commands(),
        ];
        let response =
            build_disco_info_response(req.request_iq, &identities, &features, Some(NODE_COMMANDS));
        return Some(DiscoInfoResponse::iq(response));
    }

    if let Some(node) = req.node {
        let commands = state.deps.protocol.command_registry.list_commands().await;
        if command_name_by_boundary(&commands, node, CommandBoundary::Extensions).is_some() {
            let Some((plugin, descriptor)) = state
                .deps
                .protocol
                .extension_manager
                .command_descriptors()
                .into_iter()
                .find(|(_, descriptor)| descriptor.node.as_str() == node)
            else {
                return Some(DiscoInfoResponse::error(
                    req.id,
                    req.response_from,
                    req.response_to,
                    item_not_found_iq_error("Requested item not found."),
                ));
            };
            let identities = vec![Identity::automation(Some(descriptor.name.as_str()))];
            let features = vec![
                Feature::disco_info(),
                Feature::commands(),
                Feature::new(DATA_FORMS_NS),
                Feature::new(EXTENSION_COMMAND_FORM_TYPE),
            ];
            let manifest = state
                .deps
                .protocol
                .extension_manager
                .manifest_for_plugin(plugin.as_str());
            let profile = manifest
                .as_ref()
                .and_then(|manifest| manifest.profile.as_ref());
            let form = extension_command_metadata_form(&plugin, &descriptor, profile);
            let response = build_disco_info_response_with_extensions(
                req.request_iq,
                &identities,
                &features,
                Some(node),
                &[form],
            );
            return Some(DiscoInfoResponse::iq(response));
        }

        let Some(route) = state
            .deps
            .protocol
            .extension_manager
            .route_descriptors()
            .iter()
            .find(|route| extension_route_disco_node(route) == node)
        else {
            return Some(DiscoInfoResponse::error(
                req.id,
                req.response_from,
                req.response_to,
                item_not_found_iq_error("Requested item not found."),
            ));
        };
        let identities = vec![Identity::new(
            "waddle",
            "extension-route",
            Some(route.label.as_str()),
        )];
        let mut features = vec![
            Feature::disco_info(),
            Feature::new(DATA_FORMS_NS),
            Feature::new("urn:waddle:extension:1"),
            Feature::new(EXTENSION_ROUTE_FORM_TYPE),
        ];
        features.extend(extension_namespace_feature(
            route.payload_namespace.as_str(),
        ));
        let manifest = state
            .deps
            .protocol
            .extension_manager
            .manifest_for_plugin(route.plugin.as_str());
        let profile = manifest
            .as_ref()
            .and_then(|manifest| manifest.profile.as_ref());
        let form = extension_route_metadata_form(route, profile);
        let response = build_disco_info_response_with_extensions(
            req.request_iq,
            &identities,
            &features,
            Some(node),
            &[form],
        );
        return Some(DiscoInfoResponse::iq(response));
    }

    let identities = vec![Identity::pubsub_service(Some("Waddle Extensions"))];
    let mut features = vec![
        Feature::disco_info(),
        Feature::disco_items(),
        Feature::commands(),
        Feature::pubsub(),
        Feature::pubsub_retrieve_items(),
        Feature::new("urn:waddle:extension:1"),
    ];
    features.extend(extension_features_for_disco(state));
    let response = build_disco_info_response(req.request_iq, &identities, &features, None);
    Some(DiscoInfoResponse::iq(response))
}

/// XEP-0030 on an extension bot's bare JID or `/bot`: the server answers for
/// the host-owned entity with the registry's `client/bot` identity. Any other
/// address on the extensions domain does not exist.
fn handle_extension_bot_disco_info<'a>(
    req: &'a DiscoInfoRequest<'a>,
    state: &WebSocketState,
) -> Option<DiscoInfoResponse<'a>> {
    let target: jid::Jid = req.target_to?.parse().ok()?;
    let domains = &state.deps.default_services;
    if !domains.is_extensions_address(&target) {
        return None;
    }
    let bot = crate::server::extension_bot::installed_bot(
        domains,
        &state.deps.protocol.extension_manager,
        &target,
    );
    let Some(bot) = bot.filter(|_| req.node.is_none()) else {
        return Some(DiscoInfoResponse::error(
            req.id,
            req.response_from,
            req.response_to,
            item_not_found_iq_error("Requested item not found."),
        ));
    };
    let identities = vec![Identity::client_bot(Some(bot.name.as_str()))];
    let features = vec![Feature::disco_info()];
    let response = build_disco_info_response(req.request_iq, &identities, &features, None);
    Some(DiscoInfoResponse::iq(response))
}
