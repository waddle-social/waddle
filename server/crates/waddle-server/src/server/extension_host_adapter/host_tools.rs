#[cfg(feature = "clustering")]
use crate::clustering::relay::RelayExtensionRoomSend;
use async_trait::async_trait;
use jid::{BareJid, DomainRef, Jid, NodeRef};
use waddle_extensions::types::PubSubNode as ExtensionPubSubNode;
use waddle_extensions::{host_tools as ext_host, DisplayText};
use waddle_xmpp::mam::MamQuery;

use crate::auth::Session;
use crate::db::actor::DbQueryOne;
use crate::db::{row_value, ValueExt};

use super::conversions::{
    ext_archived_message, ext_muc_affiliation, ext_muc_role, ext_presence_show,
    ext_roster_subscription, host_tool_error,
};
use super::{
    ExtensionHostAdapter, ExtensionHostAdapterError, ExtensionInvocation, HostMessageTarget,
    HostSendMessage,
};

#[async_trait]
impl ext_host::ExtensionHostTools for ExtensionHostAdapter {
    async fn list_channels(
        &self,
        context: &ext_host::InvocationContext,
        _request: ext_host::ListChannelsRequest,
    ) -> Result<ext_host::ListChannelsResponse, ext_host::HostToolError> {
        let invocation = self.invocation_for_context(context).await?;
        let channels = self
            .list_channels(&invocation, 500, 0)
            .await
            .map_err(host_tool_error)?
            .into_iter()
            .map(|channel| ext_host::ChannelSummary {
                room: channel.room,
                name: DisplayText::try_new(channel.name).ok(),
                description: None,
            })
            .collect();
        Ok(ext_host::ListChannelsResponse { channels })
    }

    async fn list_spaces(
        &self,
        context: &ext_host::InvocationContext,
        _request: ext_host::ListSpacesRequest,
    ) -> Result<ext_host::ListSpacesResponse, ext_host::HostToolError> {
        let invocation = self.invocation_for_context(context).await?;
        let spaces = self
            .list_spaces(&invocation)
            .await
            .map_err(host_tool_error)?
            .into_iter()
            .filter_map(|space| {
                Some(ext_host::SpaceSummary {
                    service: space.service,
                    node: ExtensionPubSubNode::try_new(space.node).ok()?,
                    name: None,
                    description: None,
                    channels: Vec::new(),
                })
            })
            .collect();
        Ok(ext_host::ListSpacesResponse { spaces })
    }

    async fn list_room_members(
        &self,
        context: &ext_host::InvocationContext,
        request: ext_host::ListRoomMembersRequest,
    ) -> Result<ext_host::ListRoomMembersResponse, ext_host::HostToolError> {
        let invocation = self.invocation_for_context(context).await?;
        let occupants = self
            .list_muc_members(&invocation, &request.room)
            .await
            .map_err(host_tool_error)?;
        let members = occupants
            .into_iter()
            .map(|member| ext_host::RoomMember {
                room: request.room.clone(),
                jid: member.occupant_jid,
                nick: DisplayText::try_new(member.nick).ok(),
                role: ext_muc_role(member.role),
                affiliation: ext_muc_affiliation(member.affiliation),
            })
            .collect();
        Ok(ext_host::ListRoomMembersResponse { members })
    }

    async fn get_presence(
        &self,
        context: &ext_host::InvocationContext,
        request: ext_host::GetPresenceRequest,
    ) -> Result<ext_host::GetPresenceResponse, ext_host::HostToolError> {
        let invocation = self.invocation_for_context(context).await?;
        let resources = self
            .presence(&invocation, &request.subject)
            .await
            .map_err(host_tool_error)?
            .into_iter()
            .map(|presence| ext_host::PresenceState {
                jid: presence.jid,
                availability: ext_host::PresenceAvailability::Available,
                show: ext_presence_show(presence.show),
                status: presence
                    .status
                    .and_then(|status| DisplayText::try_new(status).ok()),
                priority: i32::from(presence.priority),
            })
            .collect();
        Ok(ext_host::GetPresenceResponse { resources })
    }

    async fn get_roster(
        &self,
        context: &ext_host::InvocationContext,
        request: ext_host::GetRosterRequest,
    ) -> Result<ext_host::GetRosterResponse, ext_host::HostToolError> {
        let invocation = self.invocation_for_context(context).await?;
        let entries = self
            .roster(&invocation, &request.owner)
            .await
            .map_err(host_tool_error)?
            .into_iter()
            .map(|entry| ext_host::RosterEntry {
                jid: entry.jid,
                name: entry.name.and_then(|name| DisplayText::try_new(name).ok()),
                subscription: ext_roster_subscription(entry.subscription),
                ask: entry.ask.map(|_| ext_host::RosterAsk::Subscribe),
                groups: entry
                    .groups
                    .into_iter()
                    .filter_map(|group| DisplayText::try_new(group).ok())
                    .collect(),
            })
            .collect();
        Ok(ext_host::GetRosterResponse { entries })
    }

    async fn query_mam(
        &self,
        context: &ext_host::InvocationContext,
        query: ext_host::MamQuery,
    ) -> Result<ext_host::MamQueryResponse, ext_host::HostToolError> {
        let invocation = self.invocation_for_context(context).await?;
        let (archive, archive_kind, with) = match query.target {
            ext_host::MamTarget::Room(jid) => {
                if context
                    .source_room
                    .as_ref()
                    .is_none_or(|source_room| source_room != &jid)
                {
                    return Err(host_tool_error(ExtensionHostAdapterError::NotAuthorized));
                }
                (jid, waddle_xmpp::mam::MamArchiveKind::Room, query.sender)
            }
            ext_host::MamTarget::Conversation(_) => {
                return Err(host_tool_error(ExtensionHostAdapterError::NotAuthorized));
            }
        };
        self.authorize_archive(&invocation, &archive)
            .await
            .map_err(host_tool_error)?;
        let xmpp_query = MamQuery {
            start: query.start,
            end: query.end,
            with: with.map(jid::Jid::from),
            thread_id: query
                .thread_id
                .and_then(|thread_id| waddle_xmpp::mam::ThreadId::try_new(thread_id.as_str())),
            fulltext: query
                .text
                .and_then(|text| waddle_xmpp::mam::RichText::try_new(text.into_string())),
            max: Some(query.max_results),
            filter_before_id: None,
            filter_after_id: None,
            ids: Vec::new(),
            stanza_ids: Vec::new(),
            before_id: Some(String::new()),
            after_id: None,
            index: None,
            flip_page: false,
        };
        let result = self
            .state
            .deps
            .protocol
            .mam_storage
            .query_messages(&archive, archive_kind, &xmpp_query)
            .await
            .map_err(|error| {
                host_tool_error(ExtensionHostAdapterError::Storage(error.to_string()))
            })?;
        crate::permissions::host_grant::reach_checkpoint(
            crate::permissions::host_grant::DecisionCheckpoint::ExtensionArchiveRead,
            &archive,
        )
        .await;
        self.archive_still_authorized(&invocation, &archive)
            .await
            .map_err(host_tool_error)?;
        let messages = result
            .messages
            .into_iter()
            .filter_map(ext_archived_message)
            .collect();
        Ok(ext_host::MamQueryResponse {
            messages,
            complete: result.complete,
        })
    }

    async fn send_message(
        &self,
        context: &ext_host::InvocationContext,
        request: ext_host::SendMessageRequest,
    ) -> Result<ext_host::SendMessageResponse, ext_host::HostToolError> {
        let offered_id = waddle_extensions::StanzaId::try_new(uuid::Uuid::new_v4().to_string())
            .map_err(|error| {
                host_tool_error(ExtensionHostAdapterError::Protocol(error.to_string()))
            })?;
        let stanza_id = self.send_host_message(context, request, offered_id).await?;
        Ok(ext_host::SendMessageResponse { stanza_id })
    }

    async fn pubsub_get_items(
        &self,
        context: &ext_host::InvocationContext,
        request: ext_host::PubSubGetItemsRequest,
    ) -> Result<ext_host::PubSubGetItemsResponse, ext_host::HostToolError> {
        // Authorization: reads are limited to the PubSub nodes explicitly
        // declared by the calling extension's manifest, in the runtime of
        // the invocation's tenant.
        let Some(tenant_id) = context.tenant_id.as_ref() else {
            return Err(host_tool_error(ExtensionHostAdapterError::NotAuthorized));
        };
        let runtime = self
            .state
            .tenant_by_id(tenant_id)
            .and_then(|tenant| self.state.extension_runtime(&tenant))
            .ok_or_else(|| host_tool_error(ExtensionHostAdapterError::NotAuthorized))?;
        let manifest = runtime
            .manager()
            .manifest_for_plugin(context.plugin_id.as_str())
            .ok_or_else(|| {
                host_tool_error(ExtensionHostAdapterError::Protocol(format!(
                    "extension {} is not loaded",
                    context.plugin_id.as_str()
                )))
            })?;
        let node_name = request.node.as_str();
        if !manifest.declares_pubsub_node(&request.node) {
            return Err(ext_host::HostToolError::denied(
                DisplayText::try_new(format!(
                    "pubsub node {node_name} is outside extension {} declared nodes",
                    context.plugin_id.as_str()
                ))
                .expect("denied message non-empty"),
            ));
        }

        let owner = runtime.extensions_service().clone();
        // A node bound to a room serves only a room that serves extension
        // state: never a room an enrolled host-grant scope manages, nor one
        // whose management cannot be told now.
        use crate::server::routes::websocket::handlers::iq::{
            extension_route_room, ExtensionRouteRoom,
        };
        if extension_route_room(&self.state, &owner, node_name).await == ExtensionRouteRoom::Denied
        {
            return Err(ext_host::HostToolError::denied(
                DisplayText::try_new(format!(
                    "pubsub node {node_name} is bound to a room that serves no extension state"
                ))
                .expect("denied message non-empty"),
            ));
        }
        let id_filter = request
            .item_ids
            .iter()
            .map(|id| id.as_str().to_string())
            .collect::<Vec<_>>();
        let stored = self
            .state
            .deps
            .protocol
            .pubsub_storage
            .get_items(&owner, node_name, request.max_items, &id_filter)
            .await
            .map_err(|error| {
                host_tool_error(ExtensionHostAdapterError::Storage(error.to_string()))
            })?;
        let mut items = Vec::with_capacity(stored.len());
        for entry in stored {
            let Ok(id) = waddle_extensions::PubSubItemId::try_new(entry.id) else {
                continue;
            };
            let Some(xml) = entry.payload_xml.as_deref() else {
                continue;
            };
            let Ok(element) = xml.parse::<minidom::Element>() else {
                continue;
            };
            let Ok(payload) = waddle_extensions::ExtensionPayload::from_minidom(&element) else {
                continue;
            };
            items.push(ext_host::PubSubStoredItem {
                id,
                payload,
                publisher: entry.publisher,
            });
        }
        Ok(ext_host::PubSubGetItemsResponse { items })
    }
}

impl ExtensionHostAdapter {
    /// The host-tool send entry. `offered_id` is minted once per host call.
    pub(super) async fn send_host_message(
        &self,
        context: &ext_host::InvocationContext,
        request: ext_host::SendMessageRequest,
        offered_id: waddle_extensions::StanzaId,
    ) -> Result<waddle_extensions::StanzaId, ext_host::HostToolError> {
        let invocation = self.invocation_for_context(context).await?;
        let target = match request.target {
            #[cfg(feature = "clustering")]
            ext_host::MessageTarget::Muc(room) => {
                return self
                    .send_room_routed(
                        &invocation,
                        RelayExtensionRoomSend {
                            context: context.clone(),
                            room,
                            offered_id,
                            // Stamped per ask from the origin's remaining wait.
                            origin_budget: std::time::Duration::ZERO,
                            body: request.body,
                            thread_id: request.thread_id,
                            reply_to: request.reply_to,
                            markup: request.markup,
                            extensions: request.extensions,
                            trace: Default::default(),
                        },
                    )
                    .await;
            }
            #[cfg(not(feature = "clustering"))]
            ext_host::MessageTarget::Muc(room) => HostMessageTarget::Room(room),
            ext_host::MessageTarget::Direct(jid) => HostMessageTarget::Direct(Jid::from(jid)),
        };
        self.send_message(
            &invocation,
            HostSendMessage {
                target,
                stanza_id: offered_id,
                body: request.body.into_string(),
                thread_id: request.thread_id,
                reply_to: request.reply_to,
                markup: request.markup,
                extensions: request.extensions,
                commit_deadline: None,
            },
        )
        .await
        .map_err(host_tool_error)
    }

    pub(super) async fn invocation_for_context(
        &self,
        context: &ext_host::InvocationContext,
    ) -> Result<ExtensionInvocation, ext_host::HostToolError> {
        // The tenant is the one the invoking runtime is bound to; a context
        // without one acts for no tenant and is denied.
        let Some(tenant_id) = context.tenant_id.clone() else {
            return Err(host_tool_error(ExtensionHostAdapterError::NotAuthorized));
        };
        if context.kind == ext_host::InvocationKind::ProviderWebhook {
            let actor_jid = self
                .plugin_actor_jid(&tenant_id, &context.plugin_id)
                .map_err(host_tool_error)?;
            return Ok(ExtensionInvocation {
                tenant_id,
                session: None,
                actor_jid,
                plugin_id: context.plugin_id.clone(),
                source_room: context.source_room.clone(),
                kind: context.kind,
                provider_room_grants: context.provider_room_grants.clone(),
            });
        }
        let Some(requester) = context.requester.as_ref() else {
            return Err(host_tool_error(ExtensionHostAdapterError::NotAuthorized));
        };
        self.invocation_for_requester(
            tenant_id,
            requester,
            context.plugin_id.clone(),
            context.source_room.clone(),
            context.kind,
        )
        .await
    }

    async fn invocation_for_requester(
        &self,
        tenant_id: waddle_broker_core::identity::TenantId,
        requester: &BareJid,
        plugin_id: waddle_extensions::PluginId,
        source_room: Option<BareJid>,
        kind: ext_host::InvocationKind,
    ) -> Result<ExtensionInvocation, ext_host::HostToolError> {
        let Some(localpart) = requester.node() else {
            return Err(host_tool_error(ExtensionHostAdapterError::NotAuthorized));
        };
        // The requester is an account of the invoking tenant, never of
        // another tenant this process serves.
        let tenant = self
            .state
            .tenant_by_id(&tenant_id)
            .ok_or_else(|| host_tool_error(ExtensionHostAdapterError::NotAuthorized))?;
        if requester.domain().as_str() != tenant.domain() {
            return Err(host_tool_error(ExtensionHostAdapterError::NotAuthorized));
        }
        let session = self
            .requester_session(localpart, requester.domain())
            .await?;
        let actor_jid = requester
            .clone()
            .with_resource_str("extension-host")
            .map_err(|error| {
                host_tool_error(ExtensionHostAdapterError::Protocol(error.to_string()))
            })?;
        Ok(ExtensionInvocation {
            tenant_id,
            session: Some(session),
            actor_jid,
            plugin_id,
            source_room,
            kind,
            provider_room_grants: Vec::new(),
        })
    }

    async fn requester_session(
        &self,
        localpart: &NodeRef,
        domain: &DomainRef,
    ) -> Result<Session, ext_host::HostToolError> {
        let row = self
            .state
            .deps
            .app_state
            .db_pool
            .global_actor()
            .ask(DbQueryOne {
                // `localpart` is canonical, the form account keys are stored
                // in; the tenant keeps a same-named account of another
                // tenant from answering for the requester.
                sql: "SELECT jid, username, xmpp_localpart FROM users \
                      WHERE tenant_id = ? AND localpart_key = ? LIMIT 1"
                    .to_string(),
                params: vec![domain.as_str().into(), localpart.as_str().into()],
            })
            .await
            .map_err(|error| {
                host_tool_error(ExtensionHostAdapterError::Storage(format!("{error:?}")))
            })?;
        let Some(row) = row else {
            return self.native_requester_session(localpart, domain).await;
        };
        let user_jid = row_value(&row, 0)
            .and_then(ValueExt::as_string)
            .map_err(|error| {
                host_tool_error(ExtensionHostAdapterError::Storage(error.to_string()))
            })?;
        let username = row_value(&row, 1)
            .and_then(ValueExt::as_string)
            .map_err(|error| {
                host_tool_error(ExtensionHostAdapterError::Storage(error.to_string()))
            })?;
        let xmpp_localpart = row_value(&row, 2)
            .and_then(ValueExt::as_string)
            .map_err(|error| {
                host_tool_error(ExtensionHostAdapterError::Storage(error.to_string()))
            })?;
        Ok(Session::new(&user_jid, &username, &xmpp_localpart))
    }

    async fn native_requester_session(
        &self,
        localpart: &NodeRef,
        domain: &DomainRef,
    ) -> Result<Session, ext_host::HostToolError> {
        let user_jid = BareJid::from_parts(Some(localpart), domain);
        self.state
            .deps
            .app_state
            .db_pool
            .global_actor()
            .ask(DbQueryOne {
                sql: "SELECT 1 FROM native_users WHERE jid_key = ?".to_string(),
                params: vec![user_jid.as_str().into()],
            })
            .await
            .map_err(|error| {
                host_tool_error(ExtensionHostAdapterError::Storage(format!("{error:?}")))
            })?
            .ok_or_else(|| host_tool_error(ExtensionHostAdapterError::NotAuthorized))?;
        Ok(Session::new(
            user_jid.as_str(),
            localpart.as_str(),
            localpart.as_str(),
        ))
    }
}
