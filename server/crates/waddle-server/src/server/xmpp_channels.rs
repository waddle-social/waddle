use crate::db::actor::RowValues;
use kameo::actor::ActorRef;
use kameo::error::SendError;
use serde::Serialize;
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::muc::PinPermission;

use crate::db::actor::{DbActor, DbExecute, DbQuery, DbQueryOne};
use crate::db::{row_value, ValueExt};
use crate::permissions::{
    DeleteTuple, ForTenant, ListSubjects, PermissionActor, PermissionError, Subject, Tuple,
    WriteTuple,
};

/// The tenant whose channel catalog holds a managed room.
///
/// Each tenant has its own catalog, so a channel id names a room only within
/// one tenant: `chat` at `muc.waddle.social` and `chat` at `muc.rawkode.chat`
/// are different rooms. The deployment's default tenant
/// (`WADDLE_DEFAULT_TENANT_ID`) keeps its rows under the empty tenant key,
/// the key every row written before catalogs were scoped carries (schema
/// version 2); every other tenant keeps them under its tenant id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum CatalogTenant {
    /// The deployment's default tenant.
    Default,
    /// A tenant other than the default, loaded from the tenants directory.
    Tenant(TenantId),
}

impl CatalogTenant {
    /// The `channels.tenant_id` value of this tenant's rows.
    pub(crate) fn key(&self) -> &str {
        match self {
            Self::Default => "",
            Self::Tenant(tenant_id) => tenant_id.as_str(),
        }
    }

    /// Write a tuple about one of this tenant's channels or Spaces to the
    /// tenant's authorization store. The default tenant's tuples go where the
    /// permission actor routes an unscoped write. Another tenant's tuples
    /// name objects (`channel:chat`, `space:general`) every tenant has, so
    /// they are routed to that tenant explicitly.
    pub(crate) async fn write_tuple(
        &self,
        permission_actor: &ActorRef<PermissionActor>,
        tuple: Tuple,
    ) -> Result<(), SendError<(), PermissionError>> {
        match self {
            Self::Default => permission_actor
                .ask(WriteTuple { tuple })
                .await
                .map_err(|error| error.map_msg(|_| ())),
            Self::Tenant(tenant_id) => permission_actor
                .ask(ForTenant::new(tenant_id.clone(), WriteTuple { tuple }))
                .await
                .map_err(|error| error.map_msg(|_| ())),
        }
    }

    /// Delete a tuple about one of this tenant's channels or Spaces, routed
    /// as [`Self::write_tuple`] routes writes.
    pub(crate) async fn delete_tuple(
        &self,
        permission_actor: &ActorRef<PermissionActor>,
        tuple: Tuple,
    ) -> Result<(), SendError<(), PermissionError>> {
        match self {
            Self::Default => permission_actor
                .ask(DeleteTuple { tuple })
                .await
                .map_err(|error| error.map_msg(|_| ())),
            Self::Tenant(tenant_id) => permission_actor
                .ask(ForTenant::new(tenant_id.clone(), DeleteTuple { tuple }))
                .await
                .map_err(|error| error.map_msg(|_| ())),
        }
    }

    /// The subjects holding a relation on one of this tenant's channels or
    /// Spaces, read as [`Self::write_tuple`] routes writes.
    pub(crate) async fn list_subjects(
        &self,
        permission_actor: &ActorRef<PermissionActor>,
        list: ListSubjects,
    ) -> Result<Vec<Subject>, SendError<(), PermissionError>> {
        match self {
            Self::Default => permission_actor
                .ask(list)
                .await
                .map_err(|error| error.map_msg(|_| ())),
            Self::Tenant(tenant_id) => permission_actor
                .ask(ForTenant::new(tenant_id.clone(), list))
                .await
                .map_err(|error| error.map_msg(|_| ())),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct XmppChannelRecord {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub channel_type: String,
    pub position: i32,
    pub is_default: bool,
    /// #422: persisted pin permission so disco-info on a dormant
    /// room reflects the configured policy.
    pub pin_permission: PinPermission,
    /// Whether the room is members-only. This is the durable XMPP catalog bit
    /// used to rebuild room actors after restart.
    pub members_only: bool,
    /// Whether the room is public in MUC service discovery.
    pub public_room: bool,
    /// Whether accounts at other servers may reach the room
    /// (`RoomConfig::federated`). Written only by the room's configuration
    /// and by channel creation ([`set_xmpp_channel_federated`]); a catalog
    /// upsert leaves it as stored.
    pub federated: bool,
    pub created_at: String,
    pub updated_at: Option<String>,
}

impl XmppChannelRecord {
    /// The room configuration a managed channel's room actor starts from,
    /// including after a dormant room was evicted.
    pub(crate) fn room_config(&self) -> waddle_xmpp::muc::RoomConfig {
        waddle_xmpp::muc::RoomConfig {
            name: self.name.clone(),
            description: self.description.clone(),
            members_only: self.members_only,
            public_room: self.public_room,
            moderated: self.channel_type == "announcement",
            forum: self.channel_type == "forum",
            group_dm: self.channel_type == waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM,
            // #422: the persisted pin policy, so the actor's snapshot matches
            // the channel's last-saved value even after eviction.
            pin_permission: self.pin_permission,
            federated: self.federated,
            ..Default::default()
        }
    }
}

pub(crate) struct XmppChannelUpsert {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub channel_type: String,
    pub position: i32,
    pub is_default: bool,
    pub pin_permission: PinPermission,
    pub members_only: bool,
    pub public_room: bool,
}

fn db_string(row: &RowValues, index: usize, name: &str) -> Result<String, String> {
    row_value(row, index)
        .and_then(ValueExt::as_string)
        .map_err(|e| format!("Failed to get {name}: {e}"))
}

fn db_optional_string(row: &RowValues, index: usize, name: &str) -> Result<Option<String>, String> {
    row_value(row, index)
        .and_then(ValueExt::as_optional_string)
        .map_err(|e| format!("Failed to get {name}: {e}"))
}

fn db_i32(row: &RowValues, index: usize, name: &str) -> Result<i32, String> {
    match row_value(row, index).map_err(|e| format!("Failed to get {name}: {e}"))? {
        crate::db::Value::Integer(value) => Ok(*value as i32),
        other => Err(format!("Failed to get {name}: unexpected value {other:?}")),
    }
}

fn db_bool(row: &RowValues, index: usize, name: &str) -> Result<bool, String> {
    match row_value(row, index).map_err(|e| format!("Failed to get {name}: {e}"))? {
        crate::db::Value::Integer(value) => Ok(*value != 0),
        other => Err(format!("Failed to get {name}: unexpected value {other:?}")),
    }
}

fn effective_members_only(channel_type: &str, members_only: bool) -> bool {
    members_only
        || matches!(
            waddle_xmpp::ChannelType::parse(channel_type),
            Some(waddle_xmpp::ChannelType::GroupDm)
        )
}

fn canonical_channel_type(channel_type: &str) -> &str {
    match waddle_xmpp::ChannelType::parse(channel_type) {
        Some(channel_type) => channel_type.as_str(),
        None => channel_type,
    }
}

fn parse_channel_record(row: &RowValues) -> Result<XmppChannelRecord, String> {
    let pin_permission_raw = db_string(row, 6, "pin_permission")?;
    let pin_permission = PinPermission::from_form_value(&pin_permission_raw).ok_or_else(|| {
        format!("Failed to get pin_permission: unexpected value {pin_permission_raw:?}")
    })?;
    let raw_channel_type = db_string(row, 3, "channel_type")?;
    let channel_type = canonical_channel_type(&raw_channel_type).to_string();
    let members_only = effective_members_only(&channel_type, db_bool(row, 9, "members_only")?);
    Ok(XmppChannelRecord {
        id: db_string(row, 0, "id")?,
        name: db_string(row, 1, "name")?,
        description: db_optional_string(row, 2, "description")?,
        channel_type,
        position: db_i32(row, 4, "position")?,
        is_default: db_bool(row, 5, "is_default")?,
        pin_permission,
        members_only,
        public_room: db_bool(row, 10, "public_room")?,
        federated: db_bool(row, 11, "federated")?,
        created_at: db_string(row, 7, "created_at")?,
        updated_at: db_optional_string(row, 8, "updated_at")?,
    })
}

pub(crate) async fn get_xmpp_channel(
    actor: ActorRef<DbActor>,
    tenant: &CatalogTenant,
    channel_id: &str,
) -> Result<Option<XmppChannelRecord>, String> {
    let row = actor
        .ask(DbQueryOne {
            sql: r#"
                SELECT id, name, description, channel_type, position, is_default, pin_permission, created_at, updated_at, members_only, public_room, federated
                FROM channels
                WHERE tenant_id = ? AND id = ?
            "#
            .to_string(),
            params: vec![tenant.key().into(), channel_id.into()],
        })
        .await
        .map_err(|e| format!("Failed to query channel: {e}"))?;

    row.as_ref().map(parse_channel_record).transpose()
}

pub(crate) async fn list_xmpp_channels(
    actor: ActorRef<DbActor>,
    tenant: &CatalogTenant,
    limit: usize,
    offset: usize,
) -> Result<Vec<XmppChannelRecord>, String> {
    let rows = actor
        .ask(DbQuery {
            sql: r#"
                SELECT id, name, description, channel_type, position, is_default, pin_permission, created_at, updated_at, members_only, public_room, federated
                FROM channels
                WHERE tenant_id = ?
                ORDER BY position ASC, created_at ASC, id ASC
                LIMIT ? OFFSET ?
            "#
            .to_string(),
            params: vec![
                tenant.key().into(),
                (limit as i64).into(),
                (offset as i64).into(),
            ],
        })
        .await
        .map_err(|e| format!("Failed to query channels: {e}"))?;

    rows.iter().map(parse_channel_record).collect()
}

/// At most `limit` catalog rows of the public rooms: those the MUC service
/// lists in its public disco#items (`public_room`, no group conversation),
/// in the catalog's order. Whether a room an enrolled host-grant scope
/// manages is listed is the caller's to decide.
pub(crate) async fn list_public_xmpp_channels(
    actor: ActorRef<DbActor>,
    tenant: &CatalogTenant,
    limit: usize,
    offset: usize,
) -> Result<Vec<XmppChannelRecord>, String> {
    let rows = actor
        .ask(DbQuery {
            sql: r#"
                SELECT id, name, description, channel_type, position, is_default, pin_permission, created_at, updated_at, members_only, public_room, federated
                FROM channels
                WHERE tenant_id = ? AND public_room = ? AND channel_type <> ?
                ORDER BY position ASC, created_at ASC, id ASC
                LIMIT ? OFFSET ?
            "#
            .to_string(),
            params: vec![
                tenant.key().into(),
                true.into(),
                waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM.into(),
                (limit as i64).into(),
                (offset as i64).into(),
            ],
        })
        .await
        .map_err(|e| format!("Failed to query public channels: {e}"))?;

    rows.iter().map(parse_channel_record).collect()
}

/// At most `limit` catalog rows of the rooms MUC service discovery may list
/// to accounts at other servers: public (`public_room`), open to other
/// servers (`federated`) and no group conversation, in the catalog's order.
/// Whether a room an enrolled host-grant scope manages is listed is the
/// caller's to decide.
pub(crate) async fn list_listed_federated_xmpp_channels(
    actor: ActorRef<DbActor>,
    tenant: &CatalogTenant,
    limit: usize,
) -> Result<Vec<XmppChannelRecord>, String> {
    let rows = actor
        .ask(DbQuery {
            sql: r#"
                SELECT id, name, description, channel_type, position, is_default, pin_permission, created_at, updated_at, members_only, public_room, federated
                FROM channels
                WHERE tenant_id = ? AND federated = ? AND public_room = ? AND channel_type <> ?
                ORDER BY position ASC, created_at ASC, id ASC
                LIMIT ?
            "#
            .to_string(),
            params: vec![
                tenant.key().into(),
                true.into(),
                true.into(),
                waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM.into(),
                (limit as i64).into(),
            ],
        })
        .await
        .map_err(|e| format!("Failed to query federated channels: {e}"))?;

    rows.iter().map(parse_channel_record).collect()
}

pub(crate) async fn upsert_xmpp_channel(
    actor: ActorRef<DbActor>,
    tenant: &CatalogTenant,
    channel: &XmppChannelUpsert,
) -> Result<(), String> {
    let now = chrono::Utc::now().to_rfc3339();
    let channel_type = canonical_channel_type(&channel.channel_type);
    let members_only = effective_members_only(channel_type, channel.members_only);
    actor
        .ask(DbExecute {
            sql: r#"
                INSERT INTO channels (
                    tenant_id, id, name, description, channel_type, position, is_default,
                    pin_permission, members_only, public_room, created_at, updated_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(tenant_id, id) DO UPDATE SET
                    name = excluded.name,
                    description = excluded.description,
                    channel_type = excluded.channel_type,
                    position = excluded.position,
                    is_default = excluded.is_default,
                    pin_permission = excluded.pin_permission,
                    members_only = excluded.members_only,
                    public_room = excluded.public_room,
                    updated_at = excluded.updated_at
            "#
            .to_string(),
            params: vec![
                tenant.key().into(),
                channel.id.clone().into(),
                channel.name.clone().into(),
                channel.description.clone().into(),
                channel_type.into(),
                (channel.position as i64).into(),
                channel.is_default.into(),
                channel.pin_permission.as_form_value().into(),
                members_only.into(),
                channel.public_room.into(),
                now.clone().into(),
                now.into(),
            ],
        })
        .await
        .map_err(|e| format!("Failed to upsert channel: {e}"))?;
    Ok(())
}

/// Record whether accounts at other servers may reach the channel's room.
/// A channel without a catalog row is left without one.
pub(crate) async fn set_xmpp_channel_federated(
    actor: ActorRef<DbActor>,
    tenant: &CatalogTenant,
    channel_id: &str,
    federated: bool,
) -> Result<(), String> {
    actor
        .ask(DbExecute {
            sql: "UPDATE channels SET federated = ?, updated_at = ? WHERE tenant_id = ? AND id = ?"
                .to_string(),
            params: vec![
                federated.into(),
                chrono::Utc::now().to_rfc3339().into(),
                tenant.key().into(),
                channel_id.into(),
            ],
        })
        .await
        .map_err(|e| format!("Failed to record the channel's federated setting: {e}"))?;
    Ok(())
}

pub(crate) async fn delete_xmpp_channel(
    actor: ActorRef<DbActor>,
    tenant: &CatalogTenant,
    channel_id: &str,
) -> Result<(), String> {
    actor
        .ask(DbExecute {
            sql: "DELETE FROM channels WHERE tenant_id = ? AND id = ?".to_string(),
            params: vec![tenant.key().into(), channel_id.into()],
        })
        .await
        .map_err(|e| format!("Failed to delete channel: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        effective_members_only, parse_channel_record, upsert_xmpp_channel, CatalogTenant,
        PinPermission, XmppChannelUpsert,
    };
    use crate::db::actor::DbQueryOne;
    use crate::db::{DatabaseConfig, DatabasePool, MigrationRunner, PoolConfig};

    #[test]
    fn group_dm_catalog_rows_are_members_only_even_if_stored_flag_is_false() {
        assert!(effective_members_only(
            waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM,
            false,
        ));
        assert!(effective_members_only(" group-dm", false));
        assert!(effective_members_only("group-dm ", false));
        assert!(!effective_members_only("text", false));
        assert!(effective_members_only("text", true));
    }

    #[test]
    fn catalog_read_canonicalizes_recognized_channel_types() {
        let row = vec![
            crate::db::Value::Text("group".to_string()),
            crate::db::Value::Text("Group".to_string()),
            crate::db::Value::NullText,
            crate::db::Value::Text(" group-dm ".to_string()),
            crate::db::Value::Integer(0),
            crate::db::Value::Integer(0),
            crate::db::Value::Text("admins-only".to_string()),
            crate::db::Value::Text("2026-07-14T00:00:00Z".to_string()),
            crate::db::Value::NullText,
            crate::db::Value::Integer(0),
            crate::db::Value::Integer(0),
            crate::db::Value::Integer(0),
        ];

        let record = parse_channel_record(&row).expect("catalog row");

        assert_eq!(
            record.channel_type,
            waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM,
        );
        assert!(record.members_only);
    }

    #[tokio::test]
    async fn catalog_write_persists_canonical_group_dm_type() {
        let db_pool = DatabasePool::try_new(DatabaseConfig::default(), PoolConfig)
            .await
            .expect("db pool");
        MigrationRunner::global()
            .run(db_pool.global())
            .await
            .expect("migrations");
        let db_actor = db_pool.global_actor().clone();
        upsert_xmpp_channel(
            db_actor.clone(),
            &CatalogTenant::Default,
            &XmppChannelUpsert {
                id: "group".to_string(),
                name: "Group".to_string(),
                description: None,
                channel_type: " group-dm ".to_string(),
                position: 0,
                is_default: false,
                pin_permission: PinPermission::AdminsOnly,
                members_only: false,
                public_room: false,
            },
        )
        .await
        .expect("catalog upsert");

        let row = db_actor
            .ask(DbQueryOne {
                sql: "SELECT channel_type, members_only FROM channels WHERE id = ?".to_string(),
                params: vec!["group".into()],
            })
            .await
            .expect("catalog query")
            .expect("catalog row");

        assert_eq!(
            row,
            vec![
                waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM.into(),
                true.into(),
            ],
        );
    }
}
