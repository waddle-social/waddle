use std::collections::HashSet;

use jid::{BareJid, FullJid};

use crate::call_binding::{BindingId, CallBindingError};
use crate::call_notices::admission::{ModeratorNotice, WaiterNotice};
use crate::db::{Database, Row};
use crate::db_params;

pub(super) const BATCH: i64 = 32;
pub(super) const NOTICE_MS: i64 = 300_000;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct Version {
    pub(super) binding: BindingId,
    pub(super) account: BareJid,
    pub(super) changed: i64,
    last: Option<i64>,
    previous: Option<i64>,
    oldest: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Waiter {
    pub(super) notice: WaiterNotice,
    pub(super) device: FullJid,
}

pub(super) struct Owed {
    pub(super) version: Version,
    pub(super) room: BareJid,
    pub(super) waiter: Option<Waiter>,
    pub(super) moderator: Option<ModeratorNotice>,
}

const RECORD: &str = "SELECT w.binding_id, w.account, w.changed_at_ms, w.last_wait_at_ms,
    w.previous_wait_at_ms, w.oldest_wait_at_ms, b.call_id, w.waiter_notice, w.waiter_device,
    w.moderator_notice FROM call_waiting_room w JOIN call_sfu_bindings b USING (binding_id)";

fn decode(row: &Row) -> Result<Owed, CallBindingError> {
    let waiter = match (row.get::<Option<String>>(7)?, row.get::<Option<String>>(8)?) {
        (None, None) => None,
        (Some(notice), Some(device)) => Some(Waiter {
            notice: WaiterNotice::parse(&notice)?,
            device: device
                .parse()
                .map_err(|_| CallBindingError::InvalidRecord)?,
        }),
        _ => return Err(CallBindingError::InvalidRecord),
    };
    Ok(Owed {
        version: Version {
            binding: BindingId::from_uuid(
                row.get::<String>(0)?
                    .parse()
                    .map_err(|_| CallBindingError::InvalidRecord)?,
            ),
            account: row
                .get::<String>(1)?
                .parse()
                .map_err(|_| CallBindingError::InvalidRecord)?,
            changed: row.get(2)?,
            last: row.get(3)?,
            previous: row.get(4)?,
            oldest: row.get(5)?,
        },
        room: row
            .get::<String>(6)?
            .parse()
            .map_err(|_| CallBindingError::InvalidRecord)?,
        waiter,
        moderator: row
            .get::<Option<String>>(9)?
            .as_deref()
            .map(ModeratorNotice::parse)
            .transpose()?,
    })
}

pub(super) struct Due {
    pub(super) binding: BindingId,
    pub(super) room: BareJid,
    pub(super) device: FullJid,
}

pub(super) async fn due(db: &Database, now: i64) -> Result<Vec<Due>, CallBindingError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            "SELECT w.binding_id, b.call_id, w.waiting_device
             FROM call_waiting_room w JOIN call_sfu_bindings b USING (binding_id)
             WHERE w.state='waiting' AND w.expires_at_ms<=?
             AND b.ended_at_ms IS NULL AND b.termination_requested_at_ms IS NULL
             ORDER BY w.expires_at_ms, w.binding_id, w.account LIMIT ?",
            db_params![now, BATCH],
        )
        .await?;
    let mut due = Vec::new();
    while let Some(row) = rows.next_row() {
        due.push(Due {
            binding: BindingId::from_uuid(
                row.get::<String>(0)?
                    .parse()
                    .map_err(|_| CallBindingError::InvalidRecord)?,
            ),
            room: row
                .get::<String>(1)?
                .parse()
                .map_err(|_| CallBindingError::InvalidRecord)?,
            device: row
                .get::<String>(2)?
                .parse()
                .map_err(|_| CallBindingError::InvalidRecord)?,
        });
    }
    Ok(due)
}

pub(super) async fn owed(
    db: &Database,
    after: Option<&Version>,
) -> Result<Vec<Owed>, CallBindingError> {
    let (changed, binding, account) = after.map_or_else(
        || (-1, String::new(), ""),
        |v| (v.changed, v.binding.to_string(), v.account.as_str()),
    );
    let mut rows = db
        .guard()
        .await?
        .query(
            &format!(
                "{RECORD} WHERE (w.waiter_notice IS NOT NULL OR w.moderator_notice IS NOT NULL)
         AND (w.changed_at_ms, w.binding_id, w.account) > (?, ?, ?)
         ORDER BY w.changed_at_ms, w.binding_id, w.account LIMIT ?"
            ),
            db_params![changed, binding, account, BATCH],
        )
        .await?;
    let mut owed = Vec::new();
    while let Some(row) = rows.next_row() {
        owed.push(decode(&row)?);
    }
    Ok(owed)
}

pub(super) async fn current(db: &Database, v: &Version) -> Result<Option<Owed>, CallBindingError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            &format!("{RECORD} WHERE w.binding_id=? AND w.account=?"),
            db_params![v.binding.to_string(), v.account.as_str()],
        )
        .await?;
    Ok(rows
        .next_row()
        .as_ref()
        .map(decode)
        .transpose()?
        .filter(|row| row.version == *v))
}

/// The rooms whose live call has somebody waiting.
pub(super) async fn waiting_rooms(
    db: &Database,
    now: i64,
) -> Result<HashSet<BareJid>, CallBindingError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            "SELECT DISTINCT b.call_id
             FROM call_waiting_room w JOIN call_sfu_bindings b USING (binding_id)
             WHERE w.state='waiting' AND w.expires_at_ms>?
             AND b.ended_at_ms IS NULL AND b.termination_requested_at_ms IS NULL",
            db_params![now],
        )
        .await?;
    let mut rooms = HashSet::new();
    while let Some(row) = rows.next_row() {
        rooms.insert(
            row.get::<String>(0)?
                .parse()
                .map_err(|_| CallBindingError::InvalidRecord)?,
        );
    }
    Ok(rooms)
}

/// Who waits in `room` now and began to by `started_by`, oldest first.
pub(super) async fn waits(
    db: &Database,
    room: &BareJid,
    started_by: i64,
    now: i64,
) -> Result<Vec<Version>, CallBindingError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            &format!(
                "{RECORD} WHERE b.call_id=? AND w.state='waiting' AND w.expires_at_ms>?
         AND w.last_wait_at_ms<=? AND b.ended_at_ms IS NULL
         AND b.termination_requested_at_ms IS NULL
         ORDER BY w.last_wait_at_ms, w.account LIMIT 50"
            ),
            db_params![room.as_str(), now, started_by],
        )
        .await?;
    let mut waits = Vec::new();
    while let Some(row) = rows.next_row() {
        waits.push(decode(&row)?.version);
    }
    Ok(waits)
}

pub(super) async fn still_waits(
    db: &Database,
    v: &Version,
    now: i64,
) -> Result<bool, CallBindingError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            "SELECT 1 FROM call_waiting_room w JOIN call_sfu_bindings b USING (binding_id)
         WHERE w.binding_id=? AND w.account=? AND w.changed_at_ms=? AND w.last_wait_at_ms IS ?
         AND w.previous_wait_at_ms IS ? AND w.oldest_wait_at_ms IS ?
         AND w.state='waiting' AND w.expires_at_ms>?
         AND b.ended_at_ms IS NULL AND b.termination_requested_at_ms IS NULL",
            db_params![
                v.binding.to_string(),
                v.account.as_str(),
                v.changed,
                v.last,
                v.previous,
                v.oldest,
                now
            ],
        )
        .await?;
    Ok(rows.next_row().is_some())
}

pub(super) async fn clear(
    db: &Database,
    version: Version,
    waiter: Option<Waiter>,
    moderator: Option<ModeratorNotice>,
) -> Result<(), CallBindingError> {
    db.write(move |tx| {
        let Version { binding, account, changed, last, previous, oldest } = version;
        let binding = binding.to_string();
        if let Some(waiter) = waiter {
            tx.execute(
                "UPDATE call_waiting_room SET waiter_notice=NULL, waiter_device=NULL
                 WHERE binding_id=? AND account=? AND changed_at_ms=?
                 AND last_wait_at_ms IS ? AND previous_wait_at_ms IS ? AND oldest_wait_at_ms IS ?
                 AND waiter_notice=? AND waiter_device=?",
                db_params![&binding, account.as_str(), changed, last, previous, oldest,
                    waiter.notice.as_str(), waiter.device.as_str()],
            )?;
        }
        if let Some(moderator) = moderator {
            tx.execute(
                "UPDATE call_waiting_room SET moderator_notice=NULL
                 WHERE binding_id=? AND account=? AND changed_at_ms=?
                 AND last_wait_at_ms IS ? AND previous_wait_at_ms IS ? AND oldest_wait_at_ms IS ?
                 AND moderator_notice=?",
                db_params![&binding, account.as_str(), changed, last, previous, oldest, moderator.as_str()],
            )?;
        }
        tx.execute(
            "DELETE FROM call_waiting_room WHERE binding_id=?1 AND account=?2
             AND waiter_notice IS NULL AND moderator_notice IS NULL
             AND EXISTS (SELECT 1 FROM call_sfu_bindings WHERE binding_id=?1 AND ended_at_ms IS NOT NULL)",
            db_params![binding, account.as_str()],
        )?;
        Ok(())
    }).await
}
