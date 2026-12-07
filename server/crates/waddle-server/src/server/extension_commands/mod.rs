use crate::config::ServerConfig;
use crate::server::extension_host_tools::DeferredExtensionHostTools;
use crate::server::extension_inference_host::DeferredExtensionInferenceHost;
pub(crate) mod decoupled_test_hooks;
mod forms;
pub(crate) mod pubsub;
pub(crate) mod startup;

use crate::server::tenant_extensions::{
    ExtensionCommandInstaller, TenantExtensionRuntime, TenantExtensions,
};
use crate::server::AppState;
use forms::{
    extension_command_action, extension_command_fields, extension_data_form, extension_session_id,
};
use pubsub::{extension_command_result, ExtensionPubSubContext};
use std::sync::Arc;
use waddle_extensions::{
    host_tools as ext_host, runtime as ext_runtime, ExtensionConfig, ExtensionLoader, FullJidValue,
    LaunchContext, LaunchId, RoomJid as ExtensionRoomJid, StanzaId, WaddleId, INVOKE_COMMAND_NODE,
};
use waddle_xmpp::pubsub::PubSubStorage;

/// Registers a tenant runtime's extension commands in the runtime's own
/// command registry, each bound to the runtime's manager.
pub(crate) struct ServerExtensionCommands {
    pub(crate) pubsub_storage: Arc<dyn PubSubStorage>,
    pub(crate) app_state: Arc<AppState>,
}

#[async_trait::async_trait]
impl ExtensionCommandInstaller for ServerExtensionCommands {
    async fn install(&self, runtime: &TenantExtensionRuntime) {
        register_extension_commands(
            runtime,
            Arc::clone(&self.pubsub_storage),
            Arc::clone(&self.app_state),
        )
        .await;
    }
}

/// A submitted form named a room outside the runtime's tenant.
#[derive(Debug)]
struct ForeignFormRoom;

/// The room a submitted form names, which must be a room of the runtime's
/// tenant: a form never selects another tenant's room.
fn form_room(
    fields: &[waddle_extensions::FormFieldValue],
    muc_domain: &jid::DomainPart,
) -> Result<Option<ExtensionRoomJid>, ForeignFormRoom> {
    let Some(room) = extension_field_value(fields, "room")
        .or_else(|| extension_field_value(fields, "waddle#room_jid"))
        .and_then(|value| ExtensionRoomJid::try_new(value).ok())
    else {
        return Ok(None);
    };
    let in_tenant = room
        .as_str()
        .parse::<jid::BareJid>()
        .is_ok_and(|room| room.domain().as_str() == muc_domain.as_str());
    if !in_tenant {
        return Err(ForeignFormRoom);
    }
    Ok(Some(room))
}

fn foreign_form_room_result() -> waddle_xmpp::commands::CommandResult {
    extension_warning_result("Extension room is not a room of this service")
}

pub(crate) async fn register_extension_commands(
    runtime: &TenantExtensionRuntime,
    pubsub_storage: Arc<dyn PubSubStorage>,
    app_state: Arc<AppState>,
) {
    let extension_manager = Arc::clone(runtime.manager());
    let command_registry = Arc::clone(runtime.commands());
    let extension_pubsub_owner = runtime.extensions_service().clone();
    let muc_domain = runtime.muc_domain().clone();
    let launch_manager = Arc::clone(&extension_manager);
    let launch_storage = Arc::clone(&pubsub_storage);
    let launch_tenant = runtime.tenant_id().clone();
    let launch_owner = extension_pubsub_owner.clone();
    let launch_app_state = Arc::clone(&app_state);
    let launch_muc_domain = muc_domain.clone();
    command_registry
        .register(INVOKE_COMMAND_NODE, "Invoke extension action", move |ctx| {
            let manager = Arc::clone(&launch_manager);
            let storage =
                tenant_command_storage(&launch_app_state, &launch_tenant, &launch_storage);
            let owner = launch_owner.clone();
            let app_state = Arc::clone(&launch_app_state);
            let muc_domain = launch_muc_domain.clone();
            async move {
                let Some(storage) = storage else {
                    return unserved_tenant_command();
                };
                let submitted_form = ctx.command.form.as_ref();
                let fields = extension_command_fields(submitted_form);
                let Some(plugin) = extension_field_value(&fields, "plugin")
                    .or_else(|| extension_field_value(&fields, "waddle#plugin_id"))
                else {
                    return extension_warning_result("Extension launch is missing plugin");
                };
                let Ok(pubsub_plugin_id) = waddle_extensions::PluginId::try_new(plugin.clone())
                else {
                    return extension_warning_result("Extension launch plugin is invalid");
                };
                let Some(launch) = extension_field_value(&fields, "launch-id")
                    .or_else(|| extension_field_value(&fields, "waddle#launch_id"))
                else {
                    return extension_warning_result("Extension launch is missing launch-id");
                };
                let Some(action_id) = extension_field_value(&fields, "action")
                    .or_else(|| extension_field_value(&fields, "waddle#action_id"))
                else {
                    return extension_warning_result("Extension launch is missing action id");
                };
                let Some(launch_token) = extension_field_value(&fields, "launch-token")
                    .or_else(|| extension_field_value(&fields, "waddle#launch_token"))
                else {
                    return extension_warning_result("Extension launch is missing launch token");
                };
                let waddle_id = extension_field_value(&fields, "waddle-id")
                    .or_else(|| extension_field_value(&fields, "waddle#waddle_id"))
                    .unwrap_or_else(|| ctx.from.to_string());
                let Ok(launch_id) = LaunchId::try_new(launch) else {
                    return extension_warning_result("Extension launch id is invalid");
                };
                let Ok(waddle_id) = WaddleId::try_new(waddle_id) else {
                    return extension_warning_result("Extension launch waddle id is invalid");
                };
                let room = match form_room(&fields, &muc_domain) {
                    Ok(room) => room,
                    Err(ForeignFormRoom) => return foreign_form_room_result(),
                };
                let source_stanza_id = extension_field_value(&fields, "source-stanza-id")
                    .or_else(|| extension_field_value(&fields, "waddle#message_stanza_id"))
                    .and_then(|value| StanzaId::try_new(value).ok());
                let expires_at = extension_field_value(&fields, "expires-at")
                    .or_else(|| extension_field_value(&fields, "waddle#expires_at"))
                    .and_then(|value| waddle_extensions::Timestamp::try_new(value).ok());
                let context = LaunchContext {
                    waddle_id,
                    room,
                    source_stanza_id,
                };
                let command_session_id = ctx.command.session_id.clone();
                if !manager.validates_launch_invocation(
                    waddle_extensions::manager::LaunchValidationRequest {
                        plugin_name: &plugin,
                        action_id: &action_id,
                        launch_id: &launch_id,
                        context: &context,
                        fields: &fields,
                        expires_at: expires_at.as_ref(),
                        launch_token: &launch_token,
                    },
                ) {
                    return extension_warning_result(
                        "Extension launch token is missing, expired, or invalid",
                    );
                }
                let effects = manager
                    .invoke_launch(waddle_extensions::manager::LaunchInvocationRequest {
                        plugin_name: &plugin,
                        action_id: &action_id,
                        launch_id,
                        context,
                        requester: FullJidValue::try_new(ctx.from.to_string())
                            .expect("requester JID string is non-empty"),
                        session_id: extension_session_id(command_session_id.clone()),
                        action: ctx.command.action.map(extension_command_action),
                        fields,
                        form: submitted_form.and_then(extension_data_form),
                        expires_at,
                        launch_token: &launch_token,
                    })
                    .await;
                extension_command_result(
                    effects,
                    Some(ExtensionPubSubContext {
                        storage,
                        owner,
                        app_state,
                        extension_manager: manager,
                        muc_domain: muc_domain.clone(),
                        plugin_id: pubsub_plugin_id,
                        authenticated_user_id: ctx.authenticated_user_id,
                    }),
                    command_session_id,
                )
                .await
            }
        })
        .await;

    for (plugin_id, descriptor) in extension_manager.command_descriptors() {
        let manager = Arc::clone(&extension_manager);
        let fallback_storage = Arc::clone(&pubsub_storage);
        let tenant_id = runtime.tenant_id().clone();
        let owner = extension_pubsub_owner.clone();
        let app_state = Arc::clone(&app_state);
        let muc_domain = muc_domain.clone();
        let registered_node = descriptor.node.into_string();
        let registered_name = descriptor.name.into_string();
        let command_plugin_id = plugin_id.clone();
        command_registry
            .register(registered_node.clone(), registered_name, move |ctx| {
                let manager = Arc::clone(&manager);
                let storage = tenant_command_storage(&app_state, &tenant_id, &fallback_storage);
                let owner = owner.clone();
                let app_state = Arc::clone(&app_state);
                let muc_domain = muc_domain.clone();
                let registered_node = registered_node.clone();
                let command_plugin_id = command_plugin_id.clone();
                async move {
                    let Some(storage) = storage else {
                        return unserved_tenant_command();
                    };
                    let waddle_id = match WaddleId::try_new(ctx.from.to_string()) {
                        Ok(value) => value,
                        Err(error) => {
                            return waddle_xmpp::commands::CommandResult::Completed {
                                session_id: None,
                                form: None,
                                notes: vec![waddle_xmpp::commands::Note::error(format!(
                                    "Invalid requester JID: {error}"
                                ))],
                            };
                        }
                    };
                    let submitted_form = ctx.command.form.as_ref();
                    let fields = extension_command_fields(submitted_form);
                    let room = match form_room(&fields, &muc_domain) {
                        Ok(room) => room,
                        Err(ForeignFormRoom) => return foreign_form_room_result(),
                    };
                    if let Err(err) =
                        validate_room_ai_output_mode(&registered_node, room.as_ref(), &fields)
                    {
                        return extension_warning_result(&err);
                    }
                    let command_session_id = ctx.command.session_id.clone();
                    let requester =
                        match waddle_extensions::FullJidValue::try_new(ctx.from.to_string()) {
                            Ok(value) => value,
                            Err(error) => {
                                return waddle_xmpp::commands::CommandResult::Completed {
                                    session_id: None,
                                    form: None,
                                    notes: vec![waddle_xmpp::commands::Note::error(format!(
                                        "Invalid requester JID: {error}"
                                    ))],
                                };
                            }
                        };
                    let request = waddle_extensions::manager::CommandInvocationRequest {
                        node: &registered_node,
                        waddle_id,
                        room,
                        requester,
                        session_id: extension_session_id(command_session_id.clone()),
                        action: ctx.command.action.map(extension_command_action),
                        fields,
                        form: submitted_form.and_then(extension_data_form),
                    };
                    let cancel_rx = ctx
                        .cancel_rx
                        .unwrap_or_else(|| tokio::sync::watch::channel(false).1);
                    let effects = manager
                        .invoke_command_decoupled_with_chunks(request, cancel_rx, ctx.chunk_tx)
                        .await;
                    extension_command_result(
                        effects,
                        Some(ExtensionPubSubContext {
                            storage,
                            owner,
                            app_state,
                            extension_manager: manager,
                            muc_domain,
                            plugin_id: command_plugin_id,
                            authenticated_user_id: ctx.authenticated_user_id,
                        }),
                        command_session_id,
                    )
                    .await
                }
            })
            .await;
    }
}

/// The registry of every tenant's extension runtime, built from the
/// deployment's catalog with one shared loader. Runtimes are built by
/// [`TenantExtensions::reconcile`].
pub(crate) fn tenant_extensions(
    server_config: &ServerConfig,
    deferred_extension_host_tools: Arc<DeferredExtensionHostTools>,
    deferred_extension_inference_host: Arc<DeferredExtensionInferenceHost>,
    installer: Arc<dyn ExtensionCommandInstaller>,
) -> anyhow::Result<TenantExtensions> {
    let loader = Arc::new(ExtensionLoader::try_new()?);
    let catalog = if server_config.extensions.enabled {
        server_config.extensions.validate().map_err(|error| {
            anyhow::anyhow!("failed to initialize configured extensions: {error}")
        })?;
        server_config.extensions.clone()
    } else {
        ExtensionConfig {
            enabled: false,
            cache_dir: String::new(),
            modules: Vec::new(),
        }
    };
    Ok(TenantExtensions::new(
        loader,
        catalog,
        server_config.session_key.as_bytes(),
        deferred_extension_host_tools as Arc<dyn ext_host::ExtensionHostTools>,
        deferred_extension_inference_host as Arc<dyn ext_runtime::ExtensionInferenceHost>,
        installer,
    )
    .with_tenant_secrets_dir(server_config.tenancy.tenant_secrets_dir.clone()))
}

/// Reject private `/ai` output mode inside MUC rooms before extension execution
/// so room `/ai` prompts cannot generate hidden side-channel answers.
pub fn validate_room_ai_output_mode(
    node: &str,
    room: Option<&ExtensionRoomJid>,
    fields: &[waddle_extensions::FormFieldValue],
) -> Result<(), String> {
    if node != "urn:waddle:extension:1:ai-chatbot" || room.is_none() {
        return Ok(());
    }
    if let Some(mode) = extension_field_value(fields, "output") {
        let trimmed = mode.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("channel") {
            return Err(
                "private output mode is forbidden for /ai inside a room; room /ai always posts publicly to the channel".to_string(),
            );
        }
    }
    Ok(())
}

fn extension_field_value(
    fields: &[waddle_extensions::FormFieldValue],
    name: &str,
) -> Option<String> {
    fields
        .iter()
        .find(|field| field.name.as_str() == name)
        .and_then(|field| field.values.first())
        .map(|value| value.as_str().to_string())
}

/// The PubSub storage an extension command of `tenant_id` acts on, read
/// when the command runs: the tenant may open its services after install.
/// A tenant this process no longer serves has none
/// ([`unserved_tenant_command`]) rather than another tenant's storage.
fn tenant_command_storage(
    app_state: &AppState,
    tenant_id: &waddle_broker_core::identity::TenantId,
    deployment: &Arc<dyn PubSubStorage>,
) -> Option<Arc<dyn PubSubStorage>> {
    let storage = crate::server::tenant_background::pubsub_storage_for_tenant(
        app_state, tenant_id, deployment,
    );
    if storage.is_none() {
        tracing::warn!(%tenant_id, "Refused an extension command of a tenant this process does not serve");
    }
    storage
}

/// A command of a tenant this process no longer serves does not exist
/// (XEP-0050 `<item-not-found/>`).
fn unserved_tenant_command() -> waddle_xmpp::commands::CommandResult {
    waddle_xmpp::commands::CommandResult::Error(waddle_xmpp::XmppError::item_not_found(None))
}

fn extension_warning_result(message: &str) -> waddle_xmpp::commands::CommandResult {
    waddle_xmpp::commands::CommandResult::Completed {
        session_id: None,
        form: None,
        notes: vec![waddle_xmpp::commands::Note::error(message.to_string())],
    }
}

#[cfg(test)]
mod form_room_tests {
    use super::form_room;
    use waddle_extensions::{DataFormValue, FormFieldValue, UiActionId};

    fn room_field(value: &str) -> FormFieldValue {
        FormFieldValue {
            name: UiActionId::try_new("room").expect("field name"),
            values: vec![DataFormValue::new(value)],
        }
    }

    fn muc() -> jid::DomainPart {
        "muc.example.com".parse().expect("MUC domain")
    }

    #[test]
    fn a_form_room_of_the_runtimes_tenant_is_accepted() {
        let room = form_room(&[room_field("lounge@muc.example.com")], &muc())
            .expect("a room of the tenant is accepted")
            .expect("the form names a room");
        assert_eq!(room.as_str(), "lounge@muc.example.com");
    }

    #[test]
    fn a_form_room_of_another_tenant_is_rejected() {
        assert!(form_room(&[room_field("lounge@muc.other.test")], &muc()).is_err());
        assert!(form_room(&[room_field("lounge@example.com")], &muc()).is_err());
    }

    #[test]
    fn a_form_without_a_room_names_none() {
        assert!(matches!(form_room(&[], &muc()), Ok(None)));
    }
}
