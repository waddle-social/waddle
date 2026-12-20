use crate::db::actor::RowValues;
use kameo::actor::ActorRef;
use serde::Serialize;
use waddle_xmpp::muc::{PinPermission, WaitingRoomLevel};

use crate::db::actor::{DbActor, DbExecute, DbQuery, DbQueryOne};
use crate::db::{row_value, DatabaseError, ValueExt, WriteTransaction};
use crate::server::tenant_scope::{TenantKey, UNASSIGNED_TENANT_ID};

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
    /// The hash of the room's entry password (XEP-0045 §7.2.1), `None` for
    /// an unsecured room. Written only by the room's configuration and by
    /// channel administration ([`set_xmpp_channel_room_secret`]); a catalog
    /// upsert leaves it as stored. Never serialized.
    #[serde(skip)]
    pub room_secret: Option<waddle_xmpp::muc::RoomSecretHash>,
    /// Whether the room is closed to new activity (`urn:waddle:meeting:0`):
    /// the row's `archived_at_ms` is set. Only the meeting lifecycle sets it.
    pub archived: bool,
    /// Who waits before entering the room's call. This row holds the only
    /// copy: [`Self::room_config`] does not carry it.
    pub waiting_room: WaitingRoomLevel,
    pub created_at: String,
    pub updated_at: Option<String>,
}

impl XmppChannelRecord {
    /// Whether this is the dedicated room of a calendar event.
    pub(crate) fn is_meeting(&self) -> bool {
        self.channel_type == waddle_xmpp::ChannelType::Meeting.as_str()
    }

    /// The room configuration a managed channel's room actor starts from,
    /// at startup and after a dormant room was evicted. The one place the
    /// catalog row becomes a configuration.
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
            room_secret: self.room_secret.clone(),
            archived: self.archived,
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
    /// The waiting-room level to store. `None` leaves a stored one alone and
    /// gives a new row the default.
    pub waiting_room: Option<WaitingRoomLevel>,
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

fn db_optional_room_secret(
    row: &RowValues,
    index: usize,
) -> Result<Option<waddle_xmpp::muc::RoomSecretHash>, String> {
    db_optional_string(row, index, "room_secret_hash")?
        .map(|stored| {
            // A stored value that is not a hash must not read as "no
            // password": that would open a protected room.
            waddle_xmpp::muc::RoomSecretHash::from_stored(stored)
                .ok_or_else(|| "Failed to get room_secret_hash: not a password hash".to_string())
        })
        .transpose()
}

fn db_waiting_room(row: &RowValues, index: usize) -> Result<WaitingRoomLevel, String> {
    db_string(row, index, "waiting_room_level")?
        .parse()
        .map_err(|e| format!("Failed to get waiting_room_level: {e}"))
}

fn effective_members_only(channel_type: &str, members_only: bool) -> bool {
    members_only
        || matches!(
            waddle_xmpp::ChannelType::parse(channel_type),
            Some(waddle_xmpp::ChannelType::GroupDm | waddle_xmpp::ChannelType::Meeting)
        )
}

/// A group conversation and an event's dedicated room are never listed.
fn effective_public_room(channel_type: &str, public_room: bool) -> bool {
    public_room
        && !matches!(
            waddle_xmpp::ChannelType::parse(channel_type),
            Some(waddle_xmpp::ChannelType::Meeting)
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
    let public_room = effective_public_room(&channel_type, db_bool(row, 10, "public_room")?);
    Ok(XmppChannelRecord {
        id: db_string(row, 0, "id")?,
        name: db_string(row, 1, "name")?,
        description: db_optional_string(row, 2, "description")?,
        channel_type,
        position: db_i32(row, 4, "position")?,
        is_default: db_bool(row, 5, "is_default")?,
        pin_permission,
        members_only,
        public_room,
        room_secret: db_optional_room_secret(row, 11)?,
        archived: !row_value(row, 12)
            .map_err(|e| format!("Failed to get archived_at_ms: {e}"))?
            .is_null(),
        waiting_room: db_waiting_room(row, 13)?,
        created_at: db_string(row, 7, "created_at")?,
        updated_at: db_optional_string(row, 8, "updated_at")?,
    })
}

pub(crate) async fn get_xmpp_channel(
    actor: ActorRef<DbActor>,
    tenant: &TenantKey,
    channel_id: &str,
) -> Result<Option<XmppChannelRecord>, String> {
    let row = actor
        .ask(DbQueryOne {
            sql: r#"
                SELECT id, name, description, channel_type, position, is_default, pin_permission, created_at, updated_at, members_only, public_room, room_secret_hash, archived_at_ms, waiting_room_level
                FROM channels
                WHERE tenant_id = ? AND id = ?
            "#
            .to_string(),
            params: vec![tenant.as_str().into(), channel_id.into()],
        })
        .await
        .map_err(|e| format!("Failed to query channel: {e}"))?;

    row.as_ref().map(parse_channel_record).transpose()
}

/// The catalog rows of `tenant`'s channels as (id, is outside the room
/// count), the part of each row a room count needs. A group conversation and
/// an event's dedicated room are not counted.
pub(crate) async fn list_xmpp_channel_kinds(
    actor: ActorRef<DbActor>,
    tenant: &TenantKey,
) -> Result<Vec<(String, bool)>, String> {
    let rows = actor
        .ask(DbQuery {
            sql: "SELECT id, channel_type FROM channels WHERE tenant_id = ?".to_string(),
            params: vec![tenant.as_str().into()],
        })
        .await
        .map_err(|e| format!("Failed to query channels: {e}"))?;
    rows.iter()
        .map(|row| {
            let id = db_string(row, 0, "id")?;
            let channel_type = db_string(row, 1, "channel_type")?;
            let uncounted = matches!(
                waddle_xmpp::ChannelType::parse(&channel_type),
                Some(waddle_xmpp::ChannelType::GroupDm | waddle_xmpp::ChannelType::Meeting)
            );
            Ok((id, uncounted))
        })
        .collect()
}

pub(crate) async fn list_xmpp_channels(
    actor: ActorRef<DbActor>,
    tenant: &TenantKey,
    limit: usize,
    offset: usize,
) -> Result<Vec<XmppChannelRecord>, String> {
    let rows = actor
        .ask(DbQuery {
            sql: r#"
                SELECT id, name, description, channel_type, position, is_default, pin_permission, created_at, updated_at, members_only, public_room, room_secret_hash, archived_at_ms, waiting_room_level
                FROM channels
                WHERE tenant_id = ?
                ORDER BY position ASC, created_at ASC, id ASC
                LIMIT ? OFFSET ?
            "#
            .to_string(),
            params: vec![
                tenant.as_str().into(),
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
    tenant: &TenantKey,
    limit: usize,
    offset: usize,
) -> Result<Vec<XmppChannelRecord>, String> {
    let rows = actor
        .ask(DbQuery {
            sql: r#"
                SELECT id, name, description, channel_type, position, is_default, pin_permission, created_at, updated_at, members_only, public_room, room_secret_hash, archived_at_ms, waiting_room_level
                FROM channels
                WHERE tenant_id = ? AND public_room = ? AND channel_type <> ?
                ORDER BY position ASC, created_at ASC, id ASC
                LIMIT ? OFFSET ?
            "#
            .to_string(),
            params: vec![
                tenant.as_str().into(),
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

pub(crate) async fn upsert_xmpp_channel(
    actor: ActorRef<DbActor>,
    tenant: &TenantKey,
    channel: &XmppChannelUpsert,
) -> Result<(), String> {
    let now = chrono::Utc::now().to_rfc3339();
    let channel_type = canonical_channel_type(&channel.channel_type);
    let members_only = effective_members_only(channel_type, channel.members_only);
    let (level_column, level_value, level_update) = match channel.waiting_room {
        Some(_) => (
            ", waiting_room_level",
            ", ?",
            ", waiting_room_level = excluded.waiting_room_level",
        ),
        None => ("", "", ""),
    };
    let mut params = vec![
        tenant.as_str().into(),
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
    ];
    params.extend(channel.waiting_room.map(|level| level.as_str().into()));
    actor
        .ask(DbExecute {
            sql: format!(
                r#"
                INSERT INTO channels (
                    tenant_id, id, name, description, channel_type, position, is_default,
                    pin_permission, members_only, public_room, created_at, updated_at{level_column}
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?{level_value})
                ON CONFLICT(tenant_id, id) DO UPDATE SET
                    name = excluded.name,
                    description = excluded.description,
                    channel_type = excluded.channel_type,
                    position = excluded.position,
                    is_default = excluded.is_default,
                    pin_permission = excluded.pin_permission,
                    members_only = excluded.members_only,
                    public_room = excluded.public_room,
                    updated_at = excluded.updated_at{level_update}
            "#
            ),
            params,
        })
        .await
        .map_err(|e| format!("Failed to upsert channel: {e}"))?;
    Ok(())
}

/// Set the waiting-room level on the channel's catalog row, in the
/// transaction that records the change. Returns the level it replaces, or
/// `None` when the row already has `level`.
pub(crate) fn replace_waiting_room_level(
    tx: &mut WriteTransaction<'_, '_>,
    tenant: &TenantKey,
    channel_id: &str,
    level: WaitingRoomLevel,
) -> Result<Option<WaitingRoomLevel>, DatabaseError> {
    let stored = tx
        .query_one(
            "SELECT waiting_room_level FROM channels WHERE tenant_id = ? AND id = ?",
            crate::db_params![tenant.as_str(), channel_id],
        )?
        .ok_or_else(|| DatabaseError::QueryFailed("the channel has no catalog row".to_string()))?
        .get::<String>(0)?;
    let previous: WaitingRoomLevel = stored
        .parse()
        .map_err(|error| DatabaseError::QueryFailed(format!("waiting_room_level: {error}")))?;
    if previous == level {
        return Ok(None);
    }
    tx.execute(
        "UPDATE channels SET waiting_room_level = ? WHERE tenant_id = ? AND id = ?",
        crate::db_params![level.as_str(), tenant.as_str(), channel_id],
    )?;
    Ok(Some(previous))
}

/// Record the hash of the channel's room password, `None` clearing it. A
/// channel without a catalog row is left without one.
pub(crate) async fn set_xmpp_channel_room_secret(
    actor: ActorRef<DbActor>,
    tenant: &TenantKey,
    channel_id: &str,
    room_secret: Option<&waddle_xmpp::muc::RoomSecretHash>,
) -> Result<(), String> {
    actor
        .ask(DbExecute {
            sql: "UPDATE channels SET room_secret_hash = ?, updated_at = ? WHERE tenant_id = ? AND id = ?"
                .to_string(),
            params: vec![
                room_secret.map(|hash| hash.as_stored().to_owned()).into(),
                chrono::Utc::now().to_rfc3339().into(),
                tenant.as_str().into(),
                channel_id.into(),
            ],
        })
        .await
        .map_err(|e| format!("Failed to record the channel's room password: {e}"))?;
    Ok(())
}

/// Assign the catalog rows that name no tenant ([`UNASSIGNED_TENANT_ID`]:
/// rows from before the catalog was tenant-scoped, or written by an older
/// binary) to the deployment's default tenant `default_tenant`. Startup runs
/// it before the catalog is read; rerunning it changes nothing. Returns the
/// number of rows assigned.
pub(crate) async fn adopt_unassigned_channels(
    actor: ActorRef<DbActor>,
    default_tenant: &TenantKey,
) -> Result<u64, String> {
    let assigned = actor
        .ask(DbExecute {
            sql: "UPDATE channels SET tenant_id = ? WHERE tenant_id = ?".to_string(),
            params: vec![default_tenant.as_str().into(), UNASSIGNED_TENANT_ID.into()],
        })
        .await
        .map_err(|e| format!("Failed to assign channels to the default tenant: {e}"))?;
    let tuples = actor
        .ask(DbExecute {
            sql: "UPDATE permission_tuples SET tenant_id = ? WHERE tenant_id = ?".to_string(),
            params: vec![default_tenant.as_str().into(), UNASSIGNED_TENANT_ID.into()],
        })
        .await
        .map_err(|e| format!("Failed to assign permission tuples to the default tenant: {e}"))?;
    let mut extension_rows = 0;
    for table in [
        "extension_grants",
        "extension_bot_rooms",
        "provider_webhook_deliveries",
    ] {
        extension_rows += actor
            .ask(DbExecute {
                sql: format!("UPDATE {table} SET tenant_id = ? WHERE tenant_id = ?"),
                params: vec![default_tenant.as_str().into(), UNASSIGNED_TENANT_ID.into()],
            })
            .await
            .map_err(|e| format!("Failed to assign {table} to the default tenant: {e}"))?;
    }
    Ok(assigned + tuples + extension_rows)
}

pub(crate) async fn delete_xmpp_channel(
    actor: ActorRef<DbActor>,
    tenant: &TenantKey,
    channel_id: &str,
) -> Result<(), String> {
    actor
        .ask(DbExecute {
            sql: "DELETE FROM channels WHERE tenant_id = ? AND id = ?".to_string(),
            params: vec![tenant.as_str().into(), channel_id.into()],
        })
        .await
        .map_err(|e| format!("Failed to delete channel: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        adopt_unassigned_channels, effective_members_only, get_xmpp_channel, parse_channel_record,
        upsert_xmpp_channel, PinPermission, XmppChannelUpsert,
    };
    use crate::db::actor::{DbExecute, DbQueryOne};
    use crate::db::{DatabaseConfig, DatabasePool};
    use crate::server::tenant_scope::TenantKey;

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
            crate::db::Value::NullText,
            crate::db::Value::NullInteger,
            crate::db::Value::Text("outsiders".to_string()),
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
        let db_pool = DatabasePool::try_new(DatabaseConfig::default())
            .await
            .expect("db pool");
        let db_actor = db_pool.global_actor().clone();
        upsert_xmpp_channel(
            db_actor.clone(),
            &crate::server::tenant_scope::TenantKey::localhost(),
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
                waiting_room: None,
            },
        )
        .await
        .expect("catalog upsert");

        let row = db_actor
            .ask(DbQueryOne {
                sql:
                    "SELECT channel_type, members_only FROM channels WHERE tenant_id = ? AND id = ?"
                        .to_string(),
                params: vec!["localhost".into(), "group".into()],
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

    #[tokio::test]
    async fn rows_that_name_no_tenant_are_assigned_to_the_default_tenant_once() {
        let db_pool = DatabasePool::try_new(DatabaseConfig::default())
            .await
            .expect("db pool");
        let actor = db_pool.global_actor().clone();
        // As a binary from before tenant-scoped catalogs writes it.
        actor
            .ask(DbExecute {
                sql: "INSERT INTO channels (id, name) VALUES ('chat', 'Chat')".to_string(),
                params: vec![],
            })
            .await
            .expect("unscoped row");
        let default_tenant = TenantKey::localhost();
        assert!(get_xmpp_channel(actor.clone(), &default_tenant, "chat")
            .await
            .expect("catalog")
            .is_none());

        assert_eq!(
            adopt_unassigned_channels(actor.clone(), &default_tenant)
                .await
                .expect("adoption"),
            1
        );
        let row = get_xmpp_channel(actor.clone(), &default_tenant, "chat")
            .await
            .expect("catalog")
            .expect("the default tenant's chat");
        assert_eq!(row.name, "Chat");
        assert_eq!(
            adopt_unassigned_channels(actor, &default_tenant)
                .await
                .expect("adoption"),
            0
        );
    }
}
