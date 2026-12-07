//! Implementation behind the parent module facade.

use super::ActorRef;
use super::Arc;
use super::DatabaseRosterStorage;
use super::DeliveryExecutionContext;
use super::DirectDispatchMessage;
use super::GetRoom;
use super::ImmediateSink;
use super::InvocationKind;
use super::ResolvedPrincipal;
use super::Session;
use super::WebSocketState;
use super::DEPLOYMENT_SERVER_ID;
use super::{envelope_has_cross_room_launch, envelope_has_roomless_launch};
use super::{interpret, Deps};
use crate::server::routes::websocket::tenancy::TenantContext;

use super::{BareJid, FullJid, Jid};
use super::{CheckPermission, Object, ObjectType, Permission, Subject};
use super::{DisplayText, PluginId, RoomJid, StanzaId};
use super::{ExtensionHostAdapterError, ExtensionInvocation, HostMessageTarget, HostSendMessage};
use super::{GetSnapshot, RoomActor};
use super::{RosterItem, Subscription};

#[derive(Clone)]
pub struct ExtensionHostAdapter {
    pub(in crate::server::extension_host_adapter) state: Arc<WebSocketState>,
}

impl ExtensionHostAdapter {
    pub fn new(state: Arc<WebSocketState>) -> Self {
        Self { state }
    }

    pub async fn send_message(
        &self,
        invocation: &ExtensionInvocation,
        request: HostSendMessage,
    ) -> Result<StanzaId, ExtensionHostAdapterError> {
        if invocation.kind == InvocationKind::RoomMessageObserve {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        }
        match request.target {
            HostMessageTarget::Room(room) => {
                if invocation
                    .source_room
                    .as_ref()
                    .is_some_and(|source_room| source_room != &room)
                {
                    return Err(ExtensionHostAdapterError::NotAuthorized);
                }
                if invocation.kind == InvocationKind::ProviderWebhook {
                    self.authorize_provider_room(invocation, &room).await?;
                } else {
                    self.authorize_room(invocation, &room, Permission::SendMessage)
                        .await?;
                }
                let response = interpret::ExtensionRoomMessage {
                    plugin: invocation.plugin_id.clone(),
                    room: RoomJid::try_new(room.to_string())
                        .map_err(|error| ExtensionHostAdapterError::Protocol(error.to_string()))?,
                    body: DisplayText::try_new(request.body)
                        .map_err(|error| ExtensionHostAdapterError::Protocol(error.to_string()))?,
                    preferred_nick: Some(self.extension_bot_nick(invocation)),
                    stanza_id: Some(request.stanza_id),
                    thread_id: request.thread_id,
                    reply_to: request.reply_to,
                    markup: request.markup,
                    extensions: request.extensions,
                };
                if response.extensions.as_ref().is_some_and(|envelope| {
                    envelope_has_cross_room_launch(envelope, &room)
                        || envelope_has_roomless_launch(envelope)
                }) {
                    return Err(ExtensionHostAdapterError::NotAuthorized);
                }
                self.dispatch_groupchat(invocation, room, response, request.commit_deadline)
                    .await
            }
            HostMessageTarget::Direct(target) => {
                if invocation.kind == InvocationKind::ProviderWebhook {
                    return Err(ExtensionHostAdapterError::NotAuthorized);
                }
                self.authorize_direct_send(invocation, &target).await?;
                self.dispatch_direct(
                    invocation,
                    target,
                    DirectDispatchMessage {
                        stanza_id: request.stanza_id.clone(),
                        body: request.body,
                        thread_id: request.thread_id,
                        reply_to: request.reply_to,
                        markup: request.markup,
                    },
                )
                .await?;
                Ok(request.stanza_id)
            }
        }
    }

    /// The Spaces service of the tenant that serves the invoking account.
    /// An invoker with no session, or that no active tenant serves, has
    /// none.
    pub(in crate::server::extension_host_adapter) fn spaces_jid(
        &self,
        invocation: &ExtensionInvocation,
    ) -> Result<BareJid, ExtensionHostAdapterError> {
        let Some(session) = invocation.session.as_ref() else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        let account = session
            .user_jid
            .parse::<BareJid>()
            .map_err(|_| ExtensionHostAdapterError::NotAuthorized)?;
        let tenant = self
            .state
            .tenant_of(&account)
            .ok_or(ExtensionHostAdapterError::NotAuthorized)?;
        tenant
            .services()
            .spaces
            .parse()
            .map_err(|error: jid::Error| ExtensionHostAdapterError::Protocol(error.to_string()))
    }

    /// Whether the invoking account holds `permission` on the Space `node`
    /// of `spaces_jid`, or owns the deployment, decided by the store of the
    /// tenant running the Spaces service.
    pub(in crate::server::extension_host_adapter) async fn space_allowed(
        &self,
        invocation: &ExtensionInvocation,
        spaces_jid: &BareJid,
        node: &str,
        permission: Permission,
    ) -> Result<bool, ExtensionHostAdapterError> {
        let Some(session) = invocation.session.as_ref() else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        let permissions = self
            .state
            .deps
            .app_state
            .space_permissions(spaces_jid)
            .map_err(|error| ExtensionHostAdapterError::Storage(error.to_string()))?;
        let subject = Subject::user(&session.user_jid);
        for (object, permission) in [
            (Object::new(ObjectType::Space, node), permission),
            (
                Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
                Permission::Owner,
            ),
        ] {
            let allowed = permissions
                .check(CheckPermission {
                    subject: subject.clone(),
                    permission,
                    object,
                })
                .await
                .map(|response| response.allowed)
                .map_err(|error| ExtensionHostAdapterError::Protocol(format!("{error:?}")))?;
            if allowed {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The tenant the invocation acts for, while this process still serves
    /// it.
    /// The PubSub storage of the tenant that invoked the host.
    pub(in crate::server::extension_host_adapter) fn invocation_pubsub(
        &self,
        invocation: &ExtensionInvocation,
    ) -> Result<std::sync::Arc<dyn waddle_xmpp::pubsub::PubSubStorage>, ExtensionHostAdapterError>
    {
        let runtime =
            crate::server::tenant_sweeps::runtime_of_tenant(&self.state, &invocation.tenant_id)
                .ok_or(ExtensionHostAdapterError::NotAuthorized)?;
        Ok(self.tenant_pubsub(&runtime))
    }

    /// `runtime`'s PubSub storage; a tenant still on the deployment's
    /// objects answers with the deployment's.
    pub(in crate::server::extension_host_adapter) fn tenant_pubsub(
        &self,
        runtime: &crate::server::tenant_runtime::TenantRuntime,
    ) -> std::sync::Arc<dyn waddle_xmpp::pubsub::PubSubStorage> {
        crate::server::tenant_background::pubsub_storage_for_tenant(
            &self.state.deps.app_state,
            runtime.tenant_id(),
            &self.state.deps.protocol.pubsub_storage,
        )
    }

    pub(in crate::server) fn invocation_tenant(
        &self,
        invocation: &ExtensionInvocation,
    ) -> Result<TenantContext, ExtensionHostAdapterError> {
        self.state
            .tenant_by_id(&invocation.tenant_id)
            .ok_or(ExtensionHostAdapterError::NotAuthorized)
    }

    pub(in crate::server::extension_host_adapter) fn extension_bot_nick(
        &self,
        invocation: &ExtensionInvocation,
    ) -> String {
        match self
            .state
            .deps
            .protocol
            .extensions
            .manager(&invocation.tenant_id)
        {
            Some(manager) => {
                crate::server::extension_bot::bot_name(&manager, &invocation.plugin_id)
            }
            None => invocation.plugin_id.as_str().to_owned(),
        }
    }

    /// Interpret dependencies acting for the tenant whose account domain is
    /// `local_domain`.
    pub(in crate::server::extension_host_adapter) fn interpret_deps<'a>(
        &'a self,
        stores: &'a crate::server::tenant_background::TenantInterpretStores,
        session: Option<&'a Session>,
        local_domain: &'a str,
    ) -> Deps<'a> {
        Deps {
            dispatch_probe_budget: None,
            ingress_delivery_uow: None,
            ingress_delivery_stop: None,
            #[cfg(test)]
            unwired: &[],
            delivery_execution_context: DeliveryExecutionContext::Live,
            effects: &ImmediateSink,
            connection_registry: &self.state.deps.protocol.connection_registry,
            user_registry: Some(&self.state.deps.protocol.user_registry),
            sm_session_registry: Some(&self.state.deps.protocol.sm_session_registry),
            mam_storage: Some(&stores.mam),
            inbox_storage: Some(&stores.inbox),
            extensions: Some(&self.state.deps.protocol.extensions),
            room_registry: Some(&self.state.deps.protocol.room_registry),
            web_socket_state: Some(&self.state),
            authenticated_principal: session.map(ResolvedPrincipal::from_authenticated_session),
            local_domain,
            blocking_storage: Some(&stores.blocking),
            message_dispatcher: Some(&self.state.deps.protocol.dispatcher),
            pending_delivery_storage: Some(&stores.pending),
            ordered_relay_origin: None,
            sfu: self.state.deps.protocol.sfu.as_deref(),
            ingress_effect_capture: None,
            direct_route_identity: None,
            host_sender: None,
            host_copy_consumer: None,
            ingress_append_context: None,
        }
    }

    /// The roster storage of the tenant `owner` is at.
    pub(in crate::server::extension_host_adapter) async fn roster_storage(
        &self,
        owner: &BareJid,
    ) -> Result<DatabaseRosterStorage, ExtensionHostAdapterError> {
        Ok(crate::server::tenant_sweeps::db_of(&self.state, owner)
            .roster_storage()
            .clone())
    }

    pub(in crate::server::extension_host_adapter) async fn roster_item(
        &self,
        owner: &BareJid,
        contact: &BareJid,
    ) -> Result<Option<RosterItem>, ExtensionHostAdapterError> {
        let storage = self.roster_storage(owner).await?;
        let row = storage
            .get_roster_item(owner, contact)
            .await
            .map_err(|error| ExtensionHostAdapterError::Storage(error.to_string()))?;
        row.map(|row| {
            Ok(RosterItem {
                jid: row.contact_jid.parse().map_err(|error: jid::Error| {
                    ExtensionHostAdapterError::Protocol(error.to_string())
                })?,
                name: row.name,
                subscription: row.subscription.parse().map_err(
                    |error: waddle_xmpp::CoreError| {
                        ExtensionHostAdapterError::Protocol(error.to_string())
                    },
                )?,
                ask: row.ask.map(|ask| ask.parse()).transpose().map_err(
                    |error: waddle_xmpp::CoreError| {
                        ExtensionHostAdapterError::Protocol(error.to_string())
                    },
                )?,
                approved: row.approved,
                groups: row.groups,
            })
        })
        .transpose()
    }

    pub(in crate::server::extension_host_adapter) async fn room_actor(
        &self,
        room: &BareJid,
    ) -> Result<ActorRef<RoomActor>, ExtensionHostAdapterError> {
        self.state
            .deps
            .protocol
            .room_registry
            .ask(GetRoom {
                room_jid: room.clone(),
            })
            .await
            .map_err(|error| ExtensionHostAdapterError::RoomActor(format!("{error:?}")))?
            .ok_or_else(|| ExtensionHostAdapterError::RoomNotFound(room.clone()))
    }

    pub(in crate::server::extension_host_adapter) async fn room_snapshot(
        &self,
        room: &BareJid,
    ) -> Result<waddle_xmpp::muc::room_actor::RoomSnapshot, ExtensionHostAdapterError> {
        self.room_actor(room)
            .await?
            .ask(GetSnapshot)
            .await
            .map_err(|error| ExtensionHostAdapterError::RoomActor(format!("{error:?}")))
    }

    pub(in crate::server::extension_host_adapter) async fn authorize_archive(
        &self,
        invocation: &ExtensionInvocation,
        archive: &BareJid,
    ) -> Result<(), ExtensionHostAdapterError> {
        if archive == &invocation.actor_jid.to_bare() {
            return Ok(());
        }
        if self
            .state
            .tenant_of(&invocation.actor_jid.to_bare())
            .is_some_and(|tenant| tenant.is_muc(archive.domain()))
        {
            return self
                .authorize_room(invocation, archive, Permission::View)
                .await;
        }
        Err(ExtensionHostAdapterError::NotAuthorized)
    }

    /// Decide again, after a protected read of `archive`, whether the
    /// invoking account may still view it, for a room an enrolled
    /// host-grant scope manages. [`Self::authorize_archive`] decided before
    /// the read; a revoke acknowledged while the read ran must keep what was
    /// read from being returned. The account's own archive and a room no
    /// scope manages keep their single check.
    pub(in crate::server::extension_host_adapter) async fn archive_still_authorized(
        &self,
        invocation: &ExtensionInvocation,
        archive: &BareJid,
    ) -> Result<(), ExtensionHostAdapterError> {
        // An invoking account at no served tenant reads nothing.
        let Some(tenant) = self.state.tenant_of(&invocation.actor_jid.to_bare()) else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        if archive == &invocation.actor_jid.to_bare() || !tenant.is_muc(archive.domain()) {
            return Ok(());
        }
        if waddle_xmpp::parse_managed_room_jid(archive).is_none() {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        }
        let Some(session) = invocation.session.as_ref() else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        match crate::server::managed_channel_policy::host_grant_channel_permission(
            &self.state.deps.app_state.host_grants,
            &session.user_jid,
            archive,
            &Permission::View,
        )
        .await
        {
            Ok(None | Some(true)) => Ok(()),
            Ok(Some(false)) => Err(ExtensionHostAdapterError::NotAuthorized),
            Err(error) => Err(ExtensionHostAdapterError::Storage(error)),
        }
    }

    pub(in crate::server::extension_host_adapter) async fn authorize_room(
        &self,
        invocation: &ExtensionInvocation,
        room: &BareJid,
        permission: Permission,
    ) -> Result<(), ExtensionHostAdapterError> {
        if self.channel_allowed(invocation, room, permission).await? {
            Ok(())
        } else {
            Err(ExtensionHostAdapterError::NotAuthorized)
        }
    }

    /// Whether the invoking account holds `permission` on the channel of the
    /// managed room `room`, a room of the invoking tenant's MUC service.
    ///
    /// A room an enrolled host-grant scope manages is decided from its
    /// canonical grants alone (`host_grant_channel_permission`): a ban there
    /// denies everything, and neither deployment ownership nor a relation
    /// the legacy stores still hold admits anything. Any other channel is
    /// decided by its relations in the store of the room's tenant, a channel
    /// ban first, with the deployment owner admitted to every permission.
    pub(in crate::server::extension_host_adapter) async fn channel_allowed(
        &self,
        invocation: &ExtensionInvocation,
        room: &BareJid,
        permission: Permission,
    ) -> Result<bool, ExtensionHostAdapterError> {
        // Only a room of the invoking tenant's MUC service: no standing,
        // deployment ownership included, reaches another tenant's room.
        if !self.invocation_tenant(invocation)?.is_muc(room.domain()) {
            return Ok(false);
        }
        let Some(session) = invocation.session.as_ref() else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(room) else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        match crate::server::managed_channel_policy::host_grant_channel_permission(
            &self.state.deps.app_state.host_grants,
            &session.user_jid,
            room,
            &permission,
        )
        .await
        {
            Ok(Some(allowed)) => return Ok(allowed),
            Ok(None) => {}
            Err(error) => return Err(ExtensionHostAdapterError::Storage(error)),
        }
        let subject = Subject::user(&session.user_jid);
        let object = Object::new(ObjectType::Channel, channel_id);
        if self
            .channel_permission_allowed(
                room,
                subject.clone(),
                object.clone(),
                Permission::Custom("outcast".into()),
            )
            .await?
        {
            return Ok(false);
        }
        if self
            .channel_permission_allowed(room, subject.clone(), object, permission)
            .await?
        {
            return Ok(true);
        }
        self.permission_allowed(
            subject,
            Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
            Permission::Owner,
        )
        .await
    }

    /// A check on the channel of `room`, answered by the store of the tenant
    /// running the room's MUC service.
    async fn channel_permission_allowed(
        &self,
        room: &BareJid,
        subject: Subject,
        object: Object,
        permission: Permission,
    ) -> Result<bool, ExtensionHostAdapterError> {
        self.state
            .deps
            .app_state
            .room_permissions(room)
            .map_err(|error| ExtensionHostAdapterError::Storage(error.to_string()))?
            .check(CheckPermission {
                subject,
                permission,
                object,
            })
            .await
            .map(|response| response.allowed)
            .map_err(|error| ExtensionHostAdapterError::Protocol(format!("{error:?}")))
    }

    pub(in crate::server::extension_host_adapter) async fn permission_allowed(
        &self,
        subject: Subject,
        object: Object,
        permission: Permission,
    ) -> Result<bool, ExtensionHostAdapterError> {
        self.state
            .deps
            .app_state
            .permission_actor
            .ask(CheckPermission {
                subject,
                permission,
                object,
            })
            .await
            .map(|response| response.allowed)
            .map_err(|error| ExtensionHostAdapterError::Protocol(format!("{error:?}")))
    }

    pub(in crate::server::extension_host_adapter) async fn authorize_direct_send(
        &self,
        invocation: &ExtensionInvocation,
        target: &Jid,
    ) -> Result<(), ExtensionHostAdapterError> {
        let target_bare = target.to_bare();
        let tenant = self.invocation_tenant(invocation)?;
        if target_bare.domain().as_str() != tenant.domain() {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        }
        let roster = self
            .roster_item(&invocation.actor_jid.to_bare(), &target_bare)
            .await?;
        if roster
            .as_ref()
            .is_some_and(|item| matches!(item.subscription, Subscription::To | Subscription::Both))
        {
            Ok(())
        } else {
            Err(ExtensionHostAdapterError::NotAuthorized)
        }
    }

    pub(in crate::server::extension_host_adapter) async fn authorize_provider_room(
        &self,
        invocation: &ExtensionInvocation,
        room: &BareJid,
    ) -> Result<(), ExtensionHostAdapterError> {
        if !invocation
            .provider_room_grants
            .iter()
            .any(|granted| granted == room)
        {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        }
        let Some(_channel_id) = waddle_xmpp::parse_managed_room_jid(room) else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        // A grant names a room of the invoking tenant's MUC service only.
        if !self.invocation_tenant(invocation)?.is_muc(room.domain()) {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        }
        // The planner resolves room ownership and local existence before joining.
        // A provider room owned remotely must reach its typed Phase-A refusal.
        Ok(())
    }

    /// The bot JID of `plugin_id` at the extensions service of the tenant
    /// `tenant_id`.
    pub(in crate::server) fn plugin_actor_jid(
        &self,
        tenant_id: &waddle_broker_core::identity::TenantId,
        plugin_id: &PluginId,
    ) -> Result<FullJid, ExtensionHostAdapterError> {
        self.state
            .tenant_by_id(tenant_id)
            .ok_or(ExtensionHostAdapterError::NotAuthorized)?
            .services()
            .extension_bot_jid(plugin_id)
            .map_err(|error| ExtensionHostAdapterError::Protocol(error.to_string()))
    }
}
