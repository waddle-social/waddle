//! Moderator choices and decisions on the owning tenant's writer.

use std::fmt;
use std::str::FromStr;

use hmac::{Hmac, KeyInit, Mac};
use jid::{BareJid, FullJid};
use opentelemetry::trace::TraceId;
use sha2::Sha256;
use uuid::Uuid;
use waddle_sfu::{CallId, Identity};
use waddle_xmpp::xep::xep0421::{generate_occupant_id, OccupantIdSecret};

use crate::audit_trail::{
    AuditActor, AuditRecord, AuditTrailStore, CallAuditEvent, CallParticipant,
};
use crate::call_binding::{
    BindingId, CallBinding, CallBindingError, CallBindingStore, CallWaitingRoom,
};
use crate::db::{Database, WriteTransaction};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Selection([u8; 32]);

impl fmt::Display for Selection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl FromStr for Selection {
    type Err = hex::FromHexError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut digest = [0; 32];
        hex::decode_to_slice(value, &mut digest)?;
        Ok(Self(digest))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Admit,
    Deny,
}

pub(crate) enum Decision {
    Missing,
    Locked,
    Answered { device: FullJid, outcome: Outcome },
}

pub(crate) struct Request {
    pub(crate) selection: Selection,
    pub(crate) outcome: Outcome,
    pub(crate) scope: SelectionScope,
}

/// Options are specific to the form that offered them.
pub(crate) struct SelectionScope {
    pub(crate) occupant_secret: OccupantIdSecret,
    mac: Hmac<Sha256>,
}

impl SelectionScope {
    pub(crate) fn new(
        occupant_secret: OccupantIdSecret,
        key: Uuid,
        session: Uuid,
    ) -> Result<Self, hmac::digest::InvalidLength> {
        let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes())?;
        mac.update(session.as_bytes());
        Ok(Self {
            occupant_secret,
            mac,
        })
    }
}

struct Waiting {
    device: FullJid,
    last: i64,
    previous: Option<i64>,
    oldest: Option<i64>,
}

impl Waiting {
    fn selection(&self, binding: BindingId, room: &BareJid, scope: &SelectionScope) -> Selection {
        let occupant = generate_occupant_id(&self.device.to_bare(), room, &scope.occupant_secret);
        let mut mac = scope.mac.clone();
        mac.update(binding.to_string().as_bytes());
        mac.update(occupant.as_str().as_bytes());
        // Starts can share a timestamp. The preceding starts distinguish
        // them even when the clock steps back.
        for start in [Some(self.last), self.previous, self.oldest] {
            mac.update(&start.unwrap_or(-1).to_be_bytes());
        }
        Selection(mac.finalize().into_bytes().into())
    }
}

macro_rules! live_waits {
    () => {
        " FROM call_waiting_room
          JOIN call_sfu_bindings USING (binding_id)
          WHERE binding_id=? AND state='waiting' AND expires_at_ms>?
          AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL"
    };
}

const WAITING: &str = concat!(
    "SELECT waiting_device, last_wait_at_ms, previous_wait_at_ms, oldest_wait_at_ms",
    live_waits!(),
    " ORDER BY last_wait_at_ms, account"
);

fn read_waiters(mut rows: crate::db::Rows) -> Result<Vec<Waiting>, CallBindingError> {
    let mut waiting = Vec::new();
    while let Some(row) = rows.next_row() {
        waiting.push(Waiting {
            device: row
                .get::<String>(0)?
                .parse()
                .map_err(|_| CallBindingError::InvalidRecord)?,
            last: row.get(1)?,
            previous: row.get(2)?,
            oldest: row.get(3)?,
        });
    }
    Ok(waiting)
}

pub(crate) async fn choices(
    db: &Database,
    binding: &CallBinding,
    room: &BareJid,
    scope: &SelectionScope,
) -> Result<Vec<(FullJid, Selection)>, CallBindingError> {
    let rows = db
        .guard()
        .await?
        .query(
            WAITING,
            crate::db_params![binding.id.to_string(), crate::time::now_ms()],
        )
        .await?;
    Ok(read_waiters(rows)?
        .into_iter()
        .map(|wait| {
            let selection = wait.selection(binding.id, room, scope);
            (wait.device, selection)
        })
        .collect())
}

pub(crate) async fn has_waiters(
    db: &Database,
    binding: BindingId,
) -> Result<bool, CallBindingError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            concat!("SELECT 1", live_waits!(), " LIMIT 1"),
            crate::db_params![binding.to_string(), crate::time::now_ms()],
        )
        .await?;
    Ok(rows.next_row().is_some())
}

pub(crate) fn decide(
    tx: &mut WriteTransaction<'_, '_>,
    expected: &CallBinding,
    tenant: &jid::DomainPart,
    request: Request,
    now: i64,
    trace: Option<TraceId>,
    audit_people: impl FnOnce(
        &CallId,
        &FullJid,
    ) -> Result<Option<(AuditActor, CallParticipant)>, CallBindingError>,
) -> Result<Decision, CallBindingError> {
    let Some(binding) = CallBindingStore::live_binding_in(tx, &expected.call_id)?
        .filter(|binding| binding.id == expected.id)
    else {
        return Ok(Decision::Missing);
    };
    if !matches!(
        CallBindingStore::waiting_room(tx, &binding, tenant)?,
        CallWaitingRoom::Level(_)
    ) {
        return Ok(Decision::Missing);
    }
    let room: BareJid = binding
        .call_id
        .as_str()
        .parse()
        .map_err(|_| CallBindingError::InvalidRecord)?;
    let wait = read_waiters(tx.query(WAITING, crate::db_params![binding.id.to_string(), now])?)?
        .into_iter()
        .find(|wait| wait.selection(binding.id, &room, &request.scope) == request.selection);
    let Some(wait) = wait else {
        return Ok(Decision::Missing);
    };
    let Some((actor, subject)) = audit_people(&binding.call_id, &wait.device)? else {
        return Ok(Decision::Missing);
    };
    if request.outcome == Outcome::Admit {
        if CallBindingStore::removed(tx, binding.id, &Identity::from_jid(wait.device.clone()))? {
            return Ok(Decision::Missing);
        }
        if CallBindingStore::locked_in(tx, binding.id)? {
            return Ok(Decision::Locked);
        }
    }
    let (sql, event) = match request.outcome {
        Outcome::Admit => (
            "UPDATE call_waiting_room SET state='admitted', waiting_device=NULL, expires_at_ms=NULL,
             waiter_notice='granted', waiter_device=waiting_device, moderator_notice='admitted',
             changed_at_ms=MAX(changed_at_ms, ?) WHERE binding_id=? AND account=?",
            CallAuditEvent::KnockAdmitted { actor, subject },
        ),
        Outcome::Deny => (
            "UPDATE call_waiting_room SET state='denied', denial_count=denial_count+1,
             waiting_device=NULL, expires_at_ms=NULL,
             waiter_notice='denied', waiter_device=waiting_device, moderator_notice='denied',
             changed_at_ms=MAX(changed_at_ms, ?)
             WHERE binding_id=? AND account=?",
            CallAuditEvent::KnockDenied { actor, subject },
        ),
    };
    tx.execute(
        sql,
        crate::db_params![now, binding.id.to_string(), wait.device.to_bare().as_str()],
    )?;
    AuditTrailStore::append(tx, &AuditRecord::for_binding(now, &binding, trace, event)?)?;
    super::signal();
    Ok(Decision::Answered {
        device: wait.device,
        outcome: request.outcome,
    })
}
