//! The waiting-room level in a room's configuration and public information
//! (#3336). The room's catalog row holds the only copy.

use jid::{BareJid, FullJid};
use waddle_xmpp::muc::{UnknownWaitingRoomLevel, WaitingRoomLevel};

use super::{WebSocketState, DATA_FORMS_NS};
use crate::audit_trail::{
    AccountSubject, AuditActor, AuditTrailError, AuditTrailStore, CallParticipant,
    RoomWaitingLevelChange,
};
use crate::db::WriteTransaction;
use crate::server::tenant_scope::TenantKey;
use crate::server::xmpp_channels::{replace_waiting_room_level, XmppChannelRecord};

/// The level of `room`, whose catalog row is `channel`. `None` for a room
/// that can have no such row: its address names no channel, or no active
/// tenant runs its service.
pub(super) fn of_room(
    state: &WebSocketState,
    room: &BareJid,
    channel: Option<&XmppChannelRecord>,
) -> Option<WaitingRoomLevel> {
    waddle_xmpp::parse_managed_room_jid(room)?;
    state.deps.app_state.tenant_key_for_room(room)?;
    Some(channel.map_or_else(WaitingRoomLevel::default, |channel| channel.waiting_room))
}

/// Whether `requester`, an owner of `room`, may set its level.
pub(super) fn settable_by(
    state: &WebSocketState,
    room: &BareJid,
    requester: Option<&FullJid>,
) -> bool {
    audit_actor(state, room, requester).is_some()
}

/// How the audit trail names `requester`. `None` where the change cannot be
/// recorded for the room's owners to read: `requester` is of another
/// deployment, so the trail has no tenant to name, or the room's tenant has
/// no database of its own.
fn audit_actor(
    state: &WebSocketState,
    room: &BareJid,
    requester: Option<&FullJid>,
) -> Option<AuditActor> {
    let account = requester?.to_bare();
    let app = &state.deps.app_state;
    let host = app.tenant_key_for_room(room)?;
    // The default tenant's database is the deployment's.
    if !host.is_deployment_default() && !state.runtime_of(room)?.has_own_services() {
        return None;
    }
    let home = app.active_tenant_at_account_domain(account.domain().as_str())?;
    let is_member = home.tenant_id == *host.tenant_id();
    let subject = AccountSubject {
        account,
        tenant: home.tenant_id.clone(),
        room_occupant: None,
    };
    Some(AuditActor::Participant(if is_member {
        CallParticipant::Member(subject)
    } else {
        CallParticipant::Visitor(subject)
    }))
}

/// Why a submitted level cannot be set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum LevelRefusal {
    #[error("The waiting room must be one of off, outsiders and everyone.")]
    Unknown,
    #[error("The waiting room cannot be set here.")]
    NotOffered,
}

impl From<UnknownWaitingRoomLevel> for LevelRefusal {
    fn from(UnknownWaitingRoomLevel: UnknownWaitingRoomLevel) -> Self {
        Self::Unknown
    }
}

/// A level an owner's configuration form sets, checked before any of the
/// form is applied.
pub(super) struct LevelChange {
    room: BareJid,
    actor: AuditActor,
    level: WaitingRoomLevel,
}

impl LevelChange {
    /// The change `iq` asks for, `None` when its form does not name the
    /// level.
    pub(super) fn requested(
        state: &WebSocketState,
        room: &BareJid,
        iq: &xmpp_parsers::iq::Iq,
        initiator: Option<&FullJid>,
    ) -> Result<Option<Self>, LevelRefusal> {
        let xmpp_parsers::iq::Iq::Set { payload: query, .. } = iq else {
            return Ok(None);
        };
        let Some(form) = query.get_child("x", DATA_FORMS_NS) else {
            return Ok(None);
        };
        let Some(level) = WaitingRoomLevel::from_config_form(form)? else {
            return Ok(None);
        };
        let actor = of_room(state, room, None)
            .and_then(|_| audit_actor(state, room, initiator))
            .ok_or(LevelRefusal::NotOffered)?;
        Ok(Some(Self {
            room: room.clone(),
            actor,
            level,
        }))
    }

    /// Whether this changes the level of the room whose catalog row is
    /// `channel`. A room without one starts at the default.
    pub(super) fn changes(&self, channel: Option<&XmppChannelRecord>) -> bool {
        channel.map_or_else(WaitingRoomLevel::default, |channel| channel.waiting_room) != self.level
    }

    /// Store the level on the room's catalog row and record the change in
    /// the audit trail, in `tx`. A level the room has already is neither.
    pub(super) fn store(
        self,
        tx: &mut WriteTransaction<'_, '_>,
        catalog: &TenantKey,
        channel_id: &str,
    ) -> Result<(), AuditTrailError> {
        let Some(previous) = replace_waiting_room_level(tx, catalog, channel_id, self.level)?
        else {
            return Ok(());
        };
        AuditTrailStore::append_room_waiting_level(
            tx,
            crate::time::now_ms(),
            &RoomWaitingLevelChange {
                room: &self.room,
                actor: &self.actor,
                from: previous,
                to: self.level,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::settable_by;
    use crate::db::{DatabaseConfig, DatabasePool};
    use crate::server::routes::websocket::test_state::{
        create_test_websocket_state_with_extension_manager, empty_extension_manager,
        TestStateOverrides,
    };
    use crate::server::tenant_routing::{ResolvedTenant, TenantHostResolver};
    use crate::server::AppState;

    /// A deployment without tenant manifests answers for every domain as its
    /// one tenant's, so an owner from another deployment must be told apart
    /// by the domain itself.
    #[tokio::test]
    async fn a_single_tenants_own_accounts_set_the_level_and_remote_ones_do_not() {
        let db_pool = Arc::new(
            DatabasePool::try_new(DatabaseConfig::default())
                .await
                .expect("database"),
        );
        let mut app_state = AppState::new(Arc::clone(&db_pool));
        app_state.tenant_resolver = Arc::new(TenantHostResolver::single_tenant(ResolvedTenant {
            tenant_id: "example.com".parse().expect("tenant"),
            xmpp_domain: "example.com".parse().expect("account domain"),
            muc_domain: "muc.example.com".parse().expect("MUC domain"),
            ..app_state.tenant_resolver.fallback_tenant()
        }));
        app_state.rebind_tenant_runtimes();
        let state = create_test_websocket_state_with_extension_manager(
            empty_extension_manager().await,
            TestStateOverrides {
                db_pool: Some(db_pool),
                app_state: Some(Arc::new(app_state)),
                ..TestStateOverrides::default()
            },
        )
        .await;
        let room = "lounge@muc.example.com".parse().expect("room");
        let settable =
            |account: &str| settable_by(&state, &room, Some(&account.parse().expect("account")));

        assert!(settable("alice@example.com/web"));
        assert!(!settable("bob@home-b.test/phone"));
    }
}
