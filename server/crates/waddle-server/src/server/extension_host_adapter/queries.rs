use jid::BareJid;
use tracing::warn;
use waddle_xmpp::roster::{RosterItem, Subscription};
use waddle_xmpp::{Affiliation, Role};

use crate::db::blocking::DatabaseBlockingStorage;
use crate::permissions::Permission;
use crate::server::routes::websocket::room_standing::occupant_moderates;

use super::conversions::{
    host_muc_affiliation, host_muc_role, host_presence_show, host_presence_show_str,
    host_roster_item, occupant_jid,
};
use super::{
    ExtensionHostAdapter, ExtensionHostAdapterError, ExtensionInvocation, HostChannel,
    HostMucMember, HostPresence, HostPresenceShow, HostRosterItem, HostSpace,
};

impl ExtensionHostAdapter {
    pub async fn list_channels(
        &self,
        invocation: &ExtensionInvocation,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<HostChannel>, ExtensionHostAdapterError> {
        // The channels listed are those of the tenant that serves the
        // invoking account: its catalog, addressed at its MUC service. An
        // invoker no active tenant serves lists nothing, rather than the
        // default tenant's channels.
        let Some(session) = invocation.session.as_ref() else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        let Ok(account) = session.user_jid.parse::<BareJid>() else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        let (Some(scope), Some(tenant)) = (
            self.state.deps.app_state.tenant_scope_for_account(&account),
            self.state.tenant_of(&account),
        ) else {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        };
        let rows = super::super::xmpp_state::list_xmpp_channels(
            crate::server::tenant_sweeps::db_of(&self.state, &account)
                .global_actor()
                .clone(),
            &scope.tenant,
            limit,
            offset,
        )
        .await
        .map_err(ExtensionHostAdapterError::Storage)?;

        let mut out = Vec::new();
        for row in rows {
            let room = waddle_xmpp::managed_room_jid(&row.id, tenant.services().muc.as_str())
                .map_err(|error| ExtensionHostAdapterError::Protocol(error.to_string()))?;
            // A channel the account may not view is left out, as is a
            // managed room whose grants cannot be read now.
            match self
                .channel_allowed(invocation, &room, Permission::View)
                .await
            {
                Ok(true) => {}
                Ok(false) | Err(ExtensionHostAdapterError::Storage(_)) => continue,
                Err(error) => return Err(error),
            }
            out.push(HostChannel {
                room,
                name: row.name,
            });
        }
        Ok(out)
    }

    pub async fn list_spaces(
        &self,
        invocation: &ExtensionInvocation,
    ) -> Result<Vec<HostSpace>, ExtensionHostAdapterError> {
        let spaces_jid = self.spaces_jid(invocation)?;
        let pubsub = self.invocation_pubsub(invocation)?;
        let nodes = pubsub
            .list_nodes(&spaces_jid)
            .await
            .map_err(|error| ExtensionHostAdapterError::Storage(error.to_string()))?;

        let mut out = Vec::new();
        for node in nodes {
            // The Space of an enrolled host-grant scope holds no grant a
            // Space listing could be decided by, and is not served through
            // PubSub; it is left out, as is a node whose enrollment cannot
            // be told.
            if self
                .state
                .deps
                .app_state
                .host_grants
                .space_enrolled_at(&spaces_jid, &node)
                .await
                != Ok(false)
            {
                continue;
            }
            if !self
                .space_allowed(invocation, &spaces_jid, &node, Permission::View)
                .await?
            {
                continue;
            }
            if pubsub
                .get_node(&spaces_jid, &node)
                .await
                .map_err(|error| ExtensionHostAdapterError::Storage(error.to_string()))?
                .is_none()
            {
                continue;
            }
            out.push(HostSpace {
                node,
                service: spaces_jid.clone(),
            });
        }
        Ok(out)
    }

    pub async fn list_muc_members(
        &self,
        invocation: &ExtensionInvocation,
        room: &BareJid,
    ) -> Result<Vec<HostMucMember>, ExtensionHostAdapterError> {
        self.authorize_room(invocation, room, Permission::View)
            .await?;
        let snapshot = self.room_snapshot(room).await?;
        let mut members = Vec::new();
        for occupant in snapshot.room.occupants.values() {
            // An extension may act on what it is told here: a standing that
            // does not count is shown as none.
            let account = occupant.real_jid.to_bare();
            let hosts = occupant_moderates(
                &self.state,
                room,
                &account,
                occupant.affiliation,
                Role::Moderator,
            )
            .await;
            let role = match occupant.role {
                Role::Moderator if !hosts => Role::Participant,
                role => role,
            };
            let affiliation = match occupant.affiliation {
                Affiliation::Owner | Affiliation::Admin if !hosts => Affiliation::None,
                affiliation => affiliation,
            };
            members.push(HostMucMember {
                occupant_jid: occupant_jid(room, &occupant.nick)?,
                nick: occupant.nick.clone(),
                role: host_muc_role(role),
                affiliation: host_muc_affiliation(affiliation),
            });
        }
        Ok(members)
    }

    pub async fn presence(
        &self,
        invocation: &ExtensionInvocation,
        target: &BareJid,
    ) -> Result<Vec<HostPresence>, ExtensionHostAdapterError> {
        if invocation.actor_jid.to_bare() != *target {
            let roster = self
                .roster_item(&invocation.actor_jid.to_bare(), target)
                .await?;
            let subscribed = roster.as_ref().is_some_and(|item| {
                matches!(item.subscription, Subscription::To | Subscription::Both)
            });
            if !subscribed {
                return Err(ExtensionHostAdapterError::NotAuthorized);
            }
            let blocking = DatabaseBlockingStorage::new(
                crate::server::tenant_sweeps::db_of(&self.state, &invocation.actor_jid.to_bare())
                    .global()
                    .clone(),
            );
            let actor_jid = jid::Jid::from(invocation.actor_jid.clone());
            let requester_blocks_target = blocking
                .is_blocked(&invocation.actor_jid.to_bare(), target)
                .await
                .map_err(|error| ExtensionHostAdapterError::Storage(error.to_string()))?;
            if requester_blocks_target {
                return Err(ExtensionHostAdapterError::NotAuthorized);
            }
            let blocked = blocking
                .is_blocked_jid(target, &actor_jid)
                .await
                .map_err(|error| ExtensionHostAdapterError::Storage(error.to_string()))?;
            if blocked {
                return Err(ExtensionHostAdapterError::NotAuthorized);
            }
        }

        let registry = &self.state.deps.protocol.connection_registry;
        let mut out = Vec::new();
        for (jid, priority) in registry.available_resources_for_user(target) {
            let state = registry.presence_state(&jid);
            out.push(HostPresence {
                jid,
                show: state
                    .as_ref()
                    .and_then(|state| state.show.as_deref())
                    .map(host_presence_show_str)
                    .unwrap_or(HostPresenceShow::Available),
                status: state.and_then(|state| state.status),
                priority,
            });
        }
        match self
            .state
            .deps
            .protocol
            .sm_session_registry
            .available_detached_presence_states_for_user(target)
            .await
        {
            Ok(states) => {
                out.extend(states.into_iter().map(|state| {
                    HostPresence {
                        jid: state.resource,
                        show: state
                            .show
                            .map(host_presence_show)
                            .unwrap_or(HostPresenceShow::Available),
                        status: state.status,
                        priority: state.priority,
                    }
                }));
            }
            Err(error) => {
                warn!(%error, bare_jid = %target, "failed to list detached presence states");
            }
        }
        Ok(out)
    }

    pub async fn roster(
        &self,
        invocation: &ExtensionInvocation,
        owner: &BareJid,
    ) -> Result<Vec<HostRosterItem>, ExtensionHostAdapterError> {
        if invocation.actor_jid.to_bare() != *owner {
            return Err(ExtensionHostAdapterError::NotAuthorized);
        }
        let storage = self.roster_storage(owner).await?;
        storage
            .get_roster(owner)
            .await
            .map_err(|error| ExtensionHostAdapterError::Storage(error.to_string()))?
            .into_iter()
            .map(|row| {
                let item = RosterItem {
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
                };
                Ok(host_roster_item(item))
            })
            .collect()
    }
}
