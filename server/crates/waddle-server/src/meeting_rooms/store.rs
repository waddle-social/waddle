//! The meeting columns of a tenant's `channels` rows.
//!
//! A dedicated meeting room is a channel of type `meeting`; its lifecycle is
//! on its row. Every change to a row that the audit trail names (created,
//! archived, removed) appends its record in the same transaction.

use jid::{BareJid, DomainPart};
use thiserror::Error;
use waddle_xmpp::muc::PinPermission;
use waddle_xmpp::ChannelType;
use waddle_xmpp_core::meeting::MeetingRoomId;

use crate::audit_trail::{
    AuditTrailError, AuditTrailStore, MeetingActor, MeetingAuditEvent, MeetingAuditRecord,
};
use crate::db::{Database, DatabaseError, Row, WriteTransaction};
use crate::server::tenant_scope::TenantKey;

const COLUMNS: &str =
    "id, meeting_event_id, meeting_organizer_jid, meeting_archive_due_ms, meeting_cancelled_at_ms, archived_at_ms";

/// How many rooms of a tenant an organiser's events have that are neither
/// cancelled nor archived.
const OPEN_COUNT: &str = "SELECT COUNT(*) FROM channels WHERE tenant_id = ? \
     AND channel_type = 'meeting' AND meeting_organizer_jid = ? \
     AND meeting_cancelled_at_ms IS NULL AND archived_at_ms IS NULL";

#[derive(Debug, Error)]
pub(crate) enum MeetingStoreError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Audit(#[from] AuditTrailError),
    #[error("meeting channel row {0} is not a meeting room's")]
    InvalidRow(String),
    #[error("the organiser already has {0} open meeting rooms")]
    TooManyRooms(u64),
    #[error("the event's id still has the live room of another organiser's event")]
    RoomOfAnotherEvent,
}

/// A dedicated meeting room as its channel row records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MeetingRoom {
    pub(crate) id: MeetingRoomId,
    pub(crate) jid: BareJid,
    /// The calendar item id of the room's event.
    pub(crate) event_id: String,
    pub(crate) organizer: Option<BareJid>,
    pub(crate) archive_due_ms: Option<i64>,
    pub(crate) cancelled_at_ms: Option<i64>,
    pub(crate) archived_at_ms: Option<i64>,
}

/// The row of a room about to be provisioned.
pub(crate) struct NewMeetingRoom<'a> {
    pub(crate) id: MeetingRoomId,
    pub(crate) event_id: &'a str,
    pub(crate) organizer: &'a BareJid,
    pub(crate) name: &'a str,
    pub(crate) archive_due_ms: Option<i64>,
}

/// The event's live room, and whether this call created it.
pub(crate) struct Provisioned {
    pub(crate) room: MeetingRoom,
    pub(crate) created: bool,
}

/// What the cancel rule did with a room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settled {
    /// It was used: kept, marked cancelled.
    Kept,
    /// Nobody used it: its row is deleted.
    Removed,
    /// Its row was gone already.
    Gone,
}

/// What archiving a room that is due came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveOutcome {
    Archived,
    /// A call is in progress in the room; it is archived by a later sweep.
    CallInProgress,
    /// Already archived, or no longer due.
    Unchanged,
}

/// One tenant's meeting rooms, in that tenant's database.
#[derive(Clone)]
pub(crate) struct MeetingRoomStore {
    db: Database,
    tenant: String,
    muc_domain: DomainPart,
}

impl MeetingRoomStore {
    pub(crate) fn new(db: Database, tenant: &TenantKey, muc_domain: DomainPart) -> Self {
        Self {
            db,
            tenant: tenant.as_str().to_owned(),
            muc_domain,
        }
    }

    pub(crate) fn database(&self) -> &Database {
        &self.db
    }

    /// The room of the event `event_id` that is not cancelled, if any.
    pub(crate) async fn live_for_event(
        &self,
        event_id: &str,
    ) -> Result<Option<MeetingRoom>, MeetingStoreError> {
        self.one(
            "meeting_event_id = ? AND meeting_cancelled_at_ms IS NULL",
            crate::db_params![self.tenant.as_str(), event_id],
        )
        .await
    }

    /// Every room whose event is not cancelled.
    pub(crate) async fn live(&self) -> Result<Vec<MeetingRoom>, MeetingStoreError> {
        self.many(
            "meeting_cancelled_at_ms IS NULL",
            crate::db_params![self.tenant.as_str()],
        )
        .await
    }

    /// The rooms due to be archived at `now_ms`.
    pub(crate) async fn due(&self, now_ms: i64) -> Result<Vec<MeetingRoom>, MeetingStoreError> {
        self.many(
            "meeting_archive_due_ms <= ? AND archived_at_ms IS NULL",
            crate::db_params![self.tenant.as_str(), now_ms],
        )
        .await
    }

    /// The rooms archived at or after `since_ms`.
    pub(crate) async fn archived_since(
        &self,
        since_ms: i64,
    ) -> Result<Vec<MeetingRoom>, MeetingStoreError> {
        self.many(
            "archived_at_ms >= ?",
            crate::db_params![self.tenant.as_str(), since_ms],
        )
        .await
    }

    /// How many rooms `organizer`'s events have that are neither cancelled
    /// nor archived: the ones the per-organiser limit counts.
    pub(crate) async fn open_count_of(
        &self,
        organizer: &BareJid,
    ) -> Result<u64, MeetingStoreError> {
        let mut rows = self
            .db
            .guard()
            .await?
            .query(
                OPEN_COUNT,
                crate::db_params![self.tenant.as_str(), organizer.to_string()],
            )
            .await?;
        let count = match rows.next().await? {
            Some(row) => row.get::<i64>(0)?,
            None => 0,
        };
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// The live room of `new.event_id`: the one on record, else `new`,
    /// inserted with its `meeting_room_created` record. The partial unique
    /// index keeps a second writer from inserting another.
    ///
    /// A live room on record is the event's only if it has the event's
    /// organiser; another's is [`MeetingStoreError::RoomOfAnotherEvent`], for
    /// the caller to settle first. A new room is refused with
    /// [`MeetingStoreError::TooManyRooms`] when the organiser already has
    /// `limit` open ones, counted in the transaction that inserts it.
    pub(crate) async fn provision(
        &self,
        new: NewMeetingRoom<'_>,
        limit: u64,
        now_ms: i64,
    ) -> Result<Provisioned, MeetingStoreError> {
        let room = MeetingRoom {
            id: new.id,
            jid: self.jid_of(new.id)?,
            event_id: new.event_id.to_owned(),
            organizer: Some(new.organizer.clone()),
            archive_due_ms: new.archive_due_ms,
            cancelled_at_ms: None,
            archived_at_ms: None,
        };
        let name = new.name.to_owned();
        let tenant = self.tenant.clone();
        let muc_domain = self.muc_domain.clone();
        let inserted = room.clone();
        let written = self
            .db
            .write(move |tx| -> Result<Provisioned, MeetingStoreError> {
                let existing = tx.query_one(
                    &format!(
                        "SELECT {COLUMNS} FROM channels WHERE tenant_id = ? AND channel_type = 'meeting' \
                         AND meeting_event_id = ? AND meeting_cancelled_at_ms IS NULL"
                    ),
                    crate::db_params![tenant.as_str(), inserted.event_id.as_str()],
                )?;
                if let Some(row) = existing {
                    let room = decode(&row, &muc_domain)?;
                    if room.organizer != inserted.organizer {
                        return Err(MeetingStoreError::RoomOfAnotherEvent);
                    }
                    return Ok(Provisioned {
                        room,
                        created: false,
                    });
                }
                let organizer = inserted.organizer.as_ref().map(BareJid::to_string);
                let open = tx
                    .query_one(OPEN_COUNT, crate::db_params![tenant.as_str(), organizer.clone()])?
                    .map(|row| row.get::<i64>(0))
                    .transpose()?
                    .unwrap_or(0);
                if u64::try_from(open).unwrap_or(0) >= limit {
                    return Err(MeetingStoreError::TooManyRooms(limit));
                }
                let now = chrono::Utc::now().to_rfc3339();
                tx.execute(
                    "INSERT INTO channels (tenant_id, id, name, channel_type, position, is_default, \
                     pin_permission, members_only, public_room, created_at, updated_at, \
                     meeting_event_id, meeting_organizer_jid, meeting_archive_due_ms) \
                     VALUES (?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    crate::db_params![
                        tenant.as_str(),
                        inserted.id.localpart(),
                        name,
                        ChannelType::Meeting.as_str(),
                        false,
                        PinPermission::Anyone.as_form_value(),
                        true,
                        false,
                        now.clone(),
                        now,
                        inserted.event_id.as_str(),
                        organizer,
                        inserted.archive_due_ms
                    ],
                )?;
                record(
                    tx,
                    &inserted,
                    MeetingActor::LifecycleService,
                    MeetingAuditEvent::MeetingRoomCreated,
                    now_ms,
                )?;
                Ok(Provisioned {
                    room: inserted,
                    created: true,
                })
            })
            .await;
        match written {
            Ok(provisioned) => Ok(provisioned),
            Err(
                refusal @ (MeetingStoreError::TooManyRooms(_)
                | MeetingStoreError::RoomOfAnotherEvent),
            ) => Err(refusal),
            // Another writer's insert won the unique index between this
            // transaction's read and its insert: theirs is the event's room.
            Err(error) => match self.live_for_event(&room.event_id).await? {
                Some(live) if live.organizer == room.organizer => Ok(Provisioned {
                    room: live,
                    created: false,
                }),
                Some(_) => Err(MeetingStoreError::RoomOfAnotherEvent),
                None => Err(error),
            },
        }
    }

    /// Record the name and archive due time the event's current content
    /// gives its live room. A cancelled or archived room keeps what it has.
    pub(crate) async fn reschedule(
        &self,
        room: &MeetingRoom,
        name: &str,
        archive_due_ms: Option<i64>,
    ) -> Result<(), MeetingStoreError> {
        self.db
            .guard()
            .await?
            .execute(
                "UPDATE channels SET name = ?, meeting_archive_due_ms = ?, updated_at = ? \
                 WHERE tenant_id = ? AND id = ? AND channel_type = 'meeting' \
                 AND meeting_cancelled_at_ms IS NULL AND archived_at_ms IS NULL \
                 AND (name <> ? OR meeting_archive_due_ms IS NOT ?)",
                crate::db_params![
                    name,
                    archive_due_ms,
                    chrono::Utc::now().to_rfc3339(),
                    self.tenant.as_str(),
                    room.id.localpart(),
                    name,
                    archive_due_ms
                ],
            )
            .await?;
        Ok(())
    }

    /// The cancel rule, in one write: a room that was used is marked
    /// cancelled and due to be archived at `archive_due_ms`; one that was
    /// not is deleted, with its `meeting_room_removed` record. A first
    /// message or call cannot fall between the check and the delete.
    pub(crate) async fn settle(
        &self,
        room: &MeetingRoom,
        actor: MeetingActor,
        now_ms: i64,
        archive_due_ms: i64,
    ) -> Result<Settled, MeetingStoreError> {
        let tenant = self.tenant.clone();
        let room = room.clone();
        self.db
            .write(move |tx| -> Result<Settled, MeetingStoreError> {
                if is_used(tx, &room.jid)? {
                    tx.execute(
                        "UPDATE channels SET meeting_cancelled_at_ms = ?, meeting_archive_due_ms = ?, updated_at = ? \
                         WHERE tenant_id = ? AND id = ? AND channel_type = 'meeting' AND meeting_cancelled_at_ms IS NULL",
                        crate::db_params![
                            now_ms,
                            archive_due_ms,
                            chrono::Utc::now().to_rfc3339(),
                            tenant.as_str(),
                            room.id.localpart()
                        ],
                    )?;
                    return Ok(Settled::Kept);
                }
                let deleted = tx.execute(
                    "DELETE FROM channels WHERE tenant_id = ? AND id = ? AND channel_type = 'meeting'",
                    crate::db_params![tenant.as_str(), room.id.localpart()],
                )?;
                if deleted == 0 {
                    return Ok(Settled::Gone);
                }
                record(
                    tx,
                    &room,
                    actor,
                    MeetingAuditEvent::MeetingRoomRemoved,
                    now_ms,
                )?;
                Ok(Settled::Removed)
            })
            .await
    }

    /// Archive a room that is due at `now_ms`, unless a call is in progress
    /// in it, with its `meeting_room_archived` record. The update is
    /// conditional, so of several nodes sweeping at once one archives.
    pub(crate) async fn archive(
        &self,
        room: &MeetingRoom,
        now_ms: i64,
    ) -> Result<ArchiveOutcome, MeetingStoreError> {
        let tenant = self.tenant.clone();
        let room = room.clone();
        self.db
            .write(move |tx| -> Result<ArchiveOutcome, MeetingStoreError> {
                if live_call(tx, &room.jid)? {
                    return Ok(ArchiveOutcome::CallInProgress);
                }
                let archived = tx.execute(
                    "UPDATE channels SET archived_at_ms = ?, updated_at = ? \
                     WHERE tenant_id = ? AND id = ? AND channel_type = 'meeting' \
                     AND archived_at_ms IS NULL AND meeting_archive_due_ms <= ?",
                    crate::db_params![
                        now_ms,
                        chrono::Utc::now().to_rfc3339(),
                        tenant.as_str(),
                        room.id.localpart(),
                        now_ms
                    ],
                )?;
                if archived == 0 {
                    return Ok(ArchiveOutcome::Unchanged);
                }
                record(
                    tx,
                    &room,
                    MeetingActor::LifecycleService,
                    MeetingAuditEvent::MeetingRoomArchived,
                    now_ms,
                )?;
                Ok(ArchiveOutcome::Archived)
            })
            .await
    }

    fn jid_of(&self, id: MeetingRoomId) -> Result<BareJid, MeetingStoreError> {
        id.room_jid(&self.muc_domain)
            .ok_or_else(|| MeetingStoreError::InvalidRow(id.localpart()))
    }

    async fn one(
        &self,
        condition: &str,
        params: Vec<crate::db::Value>,
    ) -> Result<Option<MeetingRoom>, MeetingStoreError> {
        Ok(self.many(condition, params).await?.into_iter().next())
    }

    /// The meeting rooms of this tenant matching `condition`; `params`
    /// starts with the tenant.
    async fn many(
        &self,
        condition: &str,
        params: Vec<crate::db::Value>,
    ) -> Result<Vec<MeetingRoom>, MeetingStoreError> {
        let mut rows = self
            .db
            .guard()
            .await?
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM channels WHERE tenant_id = ? AND channel_type = 'meeting' \
                     AND {condition} ORDER BY id"
                ),
                params,
            )
            .await?;
        let mut rooms = Vec::new();
        while let Some(row) = rows.next().await? {
            rooms.push(decode(&row, &self.muc_domain)?);
        }
        Ok(rooms)
    }
}

/// Append the audit record of a change to `room`'s row, in its transaction.
fn record(
    tx: &mut WriteTransaction<'_, '_>,
    room: &MeetingRoom,
    actor: MeetingActor,
    event: MeetingAuditEvent,
    now_ms: i64,
) -> Result<(), AuditTrailError> {
    AuditTrailStore::append_meeting(
        tx,
        &MeetingAuditRecord {
            occurred_at_ms: now_ms,
            actor,
            event,
            event_id: room.event_id.clone(),
            room: Some(room.jid.clone()),
        },
    )
}

/// Whether the room was ever used: an occupant's message in its archive, or
/// a call that was more than an unanswered reservation. What the room itself
/// wrote to its archive (the anchor of a call somebody started, which is
/// `from` the bare room) is not a person's message.
fn is_used(tx: &mut WriteTransaction<'_, '_>, room: &BareJid) -> Result<bool, DatabaseError> {
    let room = room.to_string();
    if tx
        .query_one(
            "SELECT 1 FROM mam_messages WHERE room_jid = ? AND from_jid <> ? LIMIT 1",
            crate::db_params![room.as_str(), room.as_str()],
        )?
        .is_some()
    {
        return Ok(true);
    }
    Ok(tx
        .query_one(
            "SELECT 1 FROM call_sfu_bindings WHERE call_id = ? \
             AND (end_reason IS NULL OR end_reason <> 'cancelled') LIMIT 1",
            crate::db_params![room.as_str()],
        )?
        .is_some())
}

/// Whether a call is in progress in `room`: a binding that has not ended.
fn live_call(tx: &mut WriteTransaction<'_, '_>, room: &BareJid) -> Result<bool, DatabaseError> {
    Ok(tx
        .query_one(
            "SELECT 1 FROM call_sfu_bindings WHERE call_id = ? AND ended_at_ms IS NULL LIMIT 1",
            crate::db_params![room.to_string()],
        )?
        .is_some())
}

fn decode(row: &Row, muc_domain: &DomainPart) -> Result<MeetingRoom, MeetingStoreError> {
    let localpart = row.get::<String>(0)?;
    let invalid = || MeetingStoreError::InvalidRow(localpart.clone());
    let id = MeetingRoomId::from_localpart(&localpart).ok_or_else(invalid)?;
    Ok(MeetingRoom {
        id,
        jid: id.room_jid(muc_domain).ok_or_else(invalid)?,
        event_id: row.get::<Option<String>>(1)?.ok_or_else(invalid)?,
        organizer: row
            .get::<Option<String>>(2)?
            .map(|jid| jid.parse::<BareJid>().map_err(|_| invalid()))
            .transpose()?,
        archive_due_ms: row.get(3)?,
        cancelled_at_ms: row.get(4)?,
        archived_at_ms: row.get(5)?,
    })
}
