use waddle_xmpp_core::meeting::VISITORS_FEATURE;

use super::{Element, Feature, WebSocketState, HOME_FEDERATION_FEATURE};
use crate::push_service::commands::DISABLE_DEVICE_NODE;
use crate::push_service::commands::REGISTER_DEVICE_NODE;

pub(super) const EXTENSION_ROUTE_FORM_TYPE: &str = "urn:waddle:extension:1:routes";
pub(super) const EXTENSION_COMMAND_FORM_TYPE: &str = "urn:waddle:extension:1:command";

/// Which XMPP component a XEP-0050 ad-hoc command lives on.
///
/// Commands are dispatched through a single [`CommandRegistry`], but
/// not every command is reachable on every component JID — admin
/// commands ride on the server JID, extension commands on
/// `extensions.<domain>`, and the push device-registration commands on
/// `push.<domain>`. The boundary classifier replaces an earlier
/// ad-hoc `bool` so adding a fourth boundary is a single
/// enum-variant addition rather than a sea of bool flips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommandBoundary {
    /// Server-JID commands (the `urn:waddle:admin:*` family).
    Server,
    /// Extension-host commands at `extensions.<domain>`.
    Extensions,
    /// Push-service commands at `push.<domain>` (XEP-0050
    /// `register-device` / `disable-device`).
    PushService,
    /// Room-scoped commands addressed to a concrete MUC room JID.
    MucRoom,
}

impl CommandBoundary {
    pub(super) fn classify(node: &str) -> Self {
        if node == waddle_extensions::INVOKE_COMMAND_NODE
            || node.starts_with("urn:waddle:extension:1:")
        {
            Self::Extensions
        } else if node == REGISTER_DEVICE_NODE || node == DISABLE_DEVICE_NODE {
            Self::PushService
        } else if matches!(
            node,
            waddle_xmpp::admin::NS_GROUP_DM_RENAME
                | waddle_xmpp::admin::NS_CALL_MUTE_ALL
                | waddle_xmpp::admin::NS_CALL_REMOVE
                | waddle_xmpp::admin::NS_CALL_ADMIT
                | waddle_xmpp::admin::NS_CALL_DENY
                | waddle_xmpp::admin::NS_CALL_LOCK
                | waddle_xmpp::admin::NS_CALL_UNLOCK
                | waddle_xmpp::admin::NS_CALL_WAITING_ROOM
        ) {
            Self::MucRoom
        } else {
            Self::Server
        }
    }
}

pub(super) fn command_refs_by_boundary(
    commands: &[(String, String)],
    boundary: CommandBoundary,
) -> Vec<(&str, &str)> {
    commands
        .iter()
        .filter(|(node, _)| CommandBoundary::classify(node) == boundary)
        .map(|(node, name)| (node.as_str(), name.as_str()))
        .collect()
}

pub(super) fn command_name_by_boundary<'a>(
    commands: &'a [(String, String)],
    node: &str,
    boundary: CommandBoundary,
) -> Option<&'a str> {
    commands
        .iter()
        .find(|(command_node, _)| {
            command_node == node && CommandBoundary::classify(command_node) == boundary
        })
        .map(|(_, name)| name.as_str())
}

pub(super) fn extension_route_disco_node(
    route: &waddle_extensions::ExtensionRouteDescriptor,
) -> String {
    format!(
        "urn:waddle:extension:1:route:{}:{}",
        route.plugin.as_str(),
        route.id.as_str()
    )
}

/// The extension payload namespaces the tenant whose account domain is
/// `domain` advertises: none when it has no extensions.
pub(super) fn extension_features_for_disco(state: &WebSocketState, domain: &str) -> Vec<Feature> {
    state
        .extension_runtime_for_account_domain(domain)
        .map(|(_, runtime)| extension_namespaces_for_disco(runtime.manager().extension_features()))
        .unwrap_or_default()
}

pub(super) fn extension_namespaces_for_disco(namespaces: Vec<String>) -> Vec<Feature> {
    namespaces
        .into_iter()
        .filter_map(|ns| extension_namespace_feature(&ns))
        .collect()
}

pub(super) fn extension_namespace_feature(namespace: &str) -> Option<Feature> {
    (namespace != HOME_FEDERATION_FEATURE && namespace != VISITORS_FEATURE)
        .then(|| Feature::new(namespace))
}

pub(super) fn extension_route_metadata_form(
    route: &waddle_extensions::ExtensionRouteDescriptor,
    profile: Option<&waddle_extensions::ExtensionProfile>,
) -> Element {
    use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType, ToElement};

    add_profile_fields(
        DataForm::new(FormType::Result)
            .add_field(Field::form_type(EXTENSION_ROUTE_FORM_TYPE))
            .add_field(Field::text_single(
                "waddle#plugin_id",
                route.plugin.as_str(),
            ))
            .add_field(Field::text_single("waddle#route_id", route.id.as_str()))
            .add_field(Field::text_single(
                "waddle#route_label",
                route.label.as_str(),
            ))
            .add_field(Field::text_single(
                "waddle#route_scope",
                route.scope.as_str(),
            ))
            .add_field(Field::text_single(
                "waddle#route_surface",
                route.surface.as_str(),
            ))
            .add_field(Field::text_single(
                "waddle#state_node",
                route.state_node.as_str(),
            ))
            .add_field(Field::text_single(
                "waddle#payload_ns",
                route.payload_namespace.as_str(),
            )),
        profile,
    )
    .to_element()
}

pub(super) fn extension_command_metadata_form(
    plugin: &waddle_extensions::PluginId,
    descriptor: &waddle_extensions::CommandDescriptor,
    profile: Option<&waddle_extensions::ExtensionProfile>,
) -> Element {
    use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType, ToElement};

    let mut form = DataForm::new(FormType::Result)
        .add_field(Field::form_type(EXTENSION_COMMAND_FORM_TYPE))
        .add_field(Field::text_single("waddle#plugin_id", plugin.as_str()))
        .add_field(Field::text_single(
            "waddle#command_node",
            descriptor.node.as_str(),
        ))
        .add_field(Field::text_single(
            "waddle#command_label",
            descriptor.name.as_str(),
        ))
        .add_field(Field::text_single(
            "waddle#command_scope",
            descriptor.scope.as_str(),
        ));
    if let Some(prefix) = descriptor.composer_prefix.as_deref() {
        form = form.add_field(Field::text_single("waddle#composer_prefix", prefix));
    }
    if let Some(field_name) = descriptor.inline_field.as_deref() {
        form = form.add_field(Field::text_single("waddle#inline_field", field_name));
    }
    if descriptor.composer_execute {
        form = form.add_field(Field::text_single("waddle#composer_execute", "true"));
    }
    form = add_profile_fields(form, profile);
    form.to_element()
}

fn add_profile_fields(
    mut form: waddle_xmpp::xep::xep0004::DataForm,
    profile: Option<&waddle_extensions::ExtensionProfile>,
) -> waddle_xmpp::xep::xep0004::DataForm {
    use waddle_xmpp::xep::xep0004::Field;

    let Some(profile) = profile else {
        return form;
    };

    form = form.add_field(Field::text_single(
        "waddle#profile_display_name",
        profile.display_name.as_str(),
    ));
    if let Some(description) = profile.description.as_ref() {
        form = form.add_field(Field::text_single(
            "waddle#profile_description",
            description.as_str(),
        ));
    }
    if let Some(accent) = profile.accent.as_deref() {
        form = form.add_field(Field::text_single("waddle#profile_accent", accent));
    }
    if let Some(avatar) = profile.avatar.as_ref() {
        form = form.add_field(Field::text_single(
            "waddle#profile_avatar_uri",
            avatar.uri.as_str(),
        ));
    }
    if let Some(label) = profile.bot_hat_label.as_ref() {
        form = form.add_field(Field::text_single("waddle#bot_hat_label", label.as_str()));
    }
    form
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(
        node: &str,
        scope: waddle_extensions::CommandScope,
        composer_prefix: Option<&str>,
        inline_field: Option<&str>,
        composer_execute: bool,
    ) -> waddle_extensions::CommandDescriptor {
        waddle_extensions::CommandDescriptor {
            node: waddle_extensions::CommandNode::try_new(node).expect("command node"),
            name: waddle_extensions::DisplayText::try_new("Test Command").expect("display text"),
            scope,
            composer_prefix: composer_prefix.map(str::to_string),
            inline_field: inline_field.map(str::to_string),
            composer_execute,
        }
    }

    fn plugin(id: &str) -> waddle_extensions::PluginId {
        waddle_extensions::PluginId::try_new(id).expect("plugin id")
    }

    fn profile() -> waddle_extensions::ExtensionProfile {
        waddle_extensions::ExtensionProfile {
            display_name: waddle_extensions::DisplayText::try_new("GitHub").expect("display name"),
            description: Some(
                waddle_extensions::DisplayText::try_new("Repository events")
                    .expect("profile description"),
            ),
            accent: Some("#238636".to_string()),
            avatar: None,
            bot_hat_label: Some(waddle_extensions::DisplayText::try_new("Bot").expect("hat label")),
        }
    }

    fn route() -> waddle_extensions::ExtensionRouteDescriptor {
        waddle_extensions::ExtensionRouteDescriptor {
            plugin: plugin("github"),
            id: waddle_extensions::RouteId::try_new("routes").expect("route id"),
            label: waddle_extensions::DisplayText::try_new("GitHub Routes").expect("route label"),
            scope: waddle_extensions::ExtensionRouteScope::Channel,
            surface: waddle_extensions::ExtensionRouteSurface::List,
            state_node: waddle_extensions::PubSubNode::try_new(
                "urn:waddle:web-integration:1:github:routes",
            )
            .expect("state node"),
            payload_namespace: waddle_extensions::PayloadNamespace::try_new(
                "urn:waddle:web-integration:1",
            )
            .expect("payload namespace"),
        }
    }

    fn field_value(form: &Element, var: &str) -> Option<String> {
        form.children()
            .filter(|c| c.name() == "field")
            .find_map(|field| {
                (field.attr("var") == Some(var)).then(|| {
                    field
                        .get_child("value", "jabber:x:data")
                        .map(|v| v.text())
                        .unwrap_or_default()
                })
            })
    }

    fn has_field(form: &Element, var: &str) -> bool {
        form.children()
            .filter(|c| c.name() == "field")
            .any(|field| field.attr("var") == Some(var))
    }

    #[test]
    fn command_metadata_form_omits_composer_prefix_when_descriptor_has_none() {
        let form = extension_command_metadata_form(
            &plugin("decision-polls"),
            &descriptor(
                "urn:waddle:extension:1:invoke",
                waddle_extensions::CommandScope::Channel,
                None,
                None,
                false,
            ),
            None,
        );
        assert!(!has_field(&form, "waddle#composer_prefix"));
        assert!(!has_field(&form, "waddle#inline_field"));
        assert!(!has_field(&form, "waddle#composer_execute"));
        assert_eq!(
            field_value(&form, "waddle#command_scope").as_deref(),
            Some("channel"),
        );
    }

    #[test]
    fn command_metadata_form_serializes_composer_prefix_and_inline_field() {
        let form = extension_command_metadata_form(
            &plugin("ai-chatbot"),
            &descriptor(
                "urn:waddle:extension:1:ai-chatbot",
                waddle_extensions::CommandScope::Global,
                Some("ai"),
                Some("prompt"),
                false,
            ),
            None,
        );
        assert_eq!(
            field_value(&form, "waddle#composer_prefix").as_deref(),
            Some("ai"),
        );
        assert_eq!(
            field_value(&form, "waddle#inline_field").as_deref(),
            Some("prompt"),
        );
    }

    #[test]
    fn command_metadata_form_includes_composer_prefix_without_inline_field() {
        let form = extension_command_metadata_form(
            &plugin("decision-polls"),
            &descriptor(
                "urn:waddle:extension:1:decision-polls",
                waddle_extensions::CommandScope::Channel,
                Some("poll"),
                None,
                false,
            ),
            None,
        );
        assert_eq!(
            field_value(&form, "waddle#composer_prefix").as_deref(),
            Some("poll"),
        );
        assert!(!has_field(&form, "waddle#inline_field"));
    }

    #[test]
    fn command_metadata_form_serializes_composer_execute_when_enabled() {
        let form = extension_command_metadata_form(
            &plugin("stargate-quotes"),
            &descriptor(
                "urn:waddle:extension:1:stargate-quotes",
                waddle_extensions::CommandScope::Channel,
                Some("stargate"),
                None,
                true,
            ),
            None,
        );

        assert_eq!(
            field_value(&form, "waddle#composer_execute").as_deref(),
            Some("true"),
        );
    }

    #[test]
    fn command_metadata_form_includes_extension_profile_fields() {
        let extension_profile = profile();
        let form = extension_command_metadata_form(
            &plugin("github"),
            &descriptor(
                "urn:waddle:extension:1:github",
                waddle_extensions::CommandScope::Channel,
                Some("github"),
                None,
                false,
            ),
            Some(&extension_profile),
        );

        assert_eq!(
            field_value(&form, "waddle#profile_display_name").as_deref(),
            Some("GitHub"),
        );
        assert_eq!(
            field_value(&form, "waddle#profile_description").as_deref(),
            Some("Repository events"),
        );
        assert_eq!(
            field_value(&form, "waddle#profile_accent").as_deref(),
            Some("#238636"),
        );
        assert_eq!(
            field_value(&form, "waddle#bot_hat_label").as_deref(),
            Some("Bot"),
        );
    }

    #[test]
    fn route_metadata_form_includes_extension_profile_fields() {
        let extension_profile = profile();
        let form = extension_route_metadata_form(&route(), Some(&extension_profile));

        assert_eq!(
            field_value(&form, "waddle#profile_display_name").as_deref(),
            Some("GitHub"),
        );
        assert_eq!(
            field_value(&form, "waddle#profile_description").as_deref(),
            Some("Repository events"),
        );
        assert_eq!(
            field_value(&form, "waddle#profile_accent").as_deref(),
            Some("#238636"),
        );
        assert_eq!(
            field_value(&form, "waddle#bot_hat_label").as_deref(),
            Some("Bot"),
        );
    }
}
