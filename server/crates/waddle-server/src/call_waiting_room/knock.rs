//! Waiting-room IQ decisions on the owning tenant's writer.

use chrono::DateTime;
use jid::{BareJid, DomainPart, FullJid};
use opentelemetry::trace::TraceId;
use waddle_sfu::{CallId, Identity};
use waddle_xmpp::xep::xep_waddle_call_admission::KnockStatus;

use super::{refusal, signal, AccountStanding};
use crate::audit_trail::{AuditActor, AuditRecord, AuditTrailStore, CallAuditEvent};
use crate::call_binding::{
    BindingId, CallBinding, CallBindingError, CallBindingStore, CallWaitingRoom,
};
use crate::db::WriteTransaction;

const WAIT_MS: i64 = 300_000;
const WINDOW_MS: i64 = 900_000;
const MAX_DENIALS: i64 = 3;
const MAX_WAITING: i64 = 50;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Knock,
    Withdraw,
    Read,
}

pub(crate) struct KnockRequest {
    pub(crate) action: Action,
    pub(crate) device: FullJid,
    pub(crate) standing: AccountStanding,
    pub(crate) actor: AuditActor,
}

pub(crate) enum Answer {
    Status(KnockStatus),
    Withdrawn,
    Missing,
    Locked,
    Removed,
    TooManyDenials,
    TooManyStarts,
    Full,
}

enum State {
    Waiting(i64),
    Admitted,
    Denied,
    Expired,
    Withdrawn,
}

impl State {
    fn status(&self) -> Result<KnockStatus, CallBindingError> {
        Ok(match self {
            Self::Waiting(expires) => KnockStatus::Waiting {
                expires: DateTime::from_timestamp_millis(*expires)
                    .ok_or(CallBindingError::InvalidTime)?,
            },
            Self::Admitted => KnockStatus::Admitted,
            Self::Denied => KnockStatus::Denied,
            Self::Expired => KnockStatus::Expired,
            Self::Withdrawn => KnockStatus::None,
        })
    }
}

struct Wait {
    state: State,
    denials: i64,
    last: Option<i64>,
    oldest: Option<i64>,
}

impl Wait {
    fn read(
        tx: &mut WriteTransaction<'_, '_>,
        binding: BindingId,
        account: &BareJid,
        now_ms: i64,
    ) -> Result<Option<Self>, CallBindingError> {
        let mut rows = tx.query(
            "SELECT state, expires_at_ms, denial_count, last_wait_at_ms, oldest_wait_at_ms
             FROM call_waiting_room WHERE binding_id=? AND account=?",
            crate::db_params![binding.to_string(), account.as_str()],
        )?;
        let Some(row) = rows.next_row() else {
            return Ok(None);
        };
        let state = match row.get::<String>(0)?.as_str() {
            "waiting" => {
                let expires = row.get::<i64>(1)?;
                if expires <= now_ms {
                    State::Expired
                } else {
                    State::Waiting(expires)
                }
            }
            "admitted" => State::Admitted,
            "denied" => State::Denied,
            "expired" => State::Expired,
            "withdrawn" => State::Withdrawn,
            _ => return Err(CallBindingError::InvalidRecord),
        };
        Ok(Some(Self {
            state,
            denials: row.get(2)?,
            last: row.get(3)?,
            oldest: row.get(4)?,
        }))
    }
}

pub(crate) fn decide(
    tx: &mut WriteTransaction<'_, '_>,
    call: &CallId,
    tenant: &DomainPart,
    request: KnockRequest,
    now_ms: i64,
    trace: Option<TraceId>,
) -> Result<Answer, CallBindingError> {
    let Some(binding) = CallBindingStore::live_binding_in(tx, call)? else {
        return Ok(Answer::Missing);
    };
    let level = CallBindingStore::waiting_room(tx, &binding, tenant)?;
    if !matches!(level, CallWaitingRoom::Level(_)) {
        return Ok(Answer::Missing);
    }
    let account = request.device.to_bare();
    if request.action == Action::Knock {
        let identity = Identity::from_jid(request.device.clone());
        if CallBindingStore::removed(tx, binding.id, &identity)? {
            return Ok(Answer::Removed);
        }
        if CallBindingStore::locked_in(tx, binding.id)? {
            return Ok(Answer::Locked);
        }
    }
    if request.action == Action::Withdraw {
        withdraw(tx, &binding, &account, now_ms, trace, request.actor, false)?;
        return Ok(Answer::Withdrawn);
    }

    let held = refusal(
        tx,
        level,
        Some(binding.id),
        &account,
        request.standing,
        true,
    )?
    .is_some();
    if !held {
        if request.action == Action::Knock {
            withdraw(tx, &binding, &account, now_ms, trace, request.actor, true)?;
        }
        return Ok(Answer::Status(KnockStatus::Admitted));
    }
    if request.action == Action::Knock {
        let AuditActor::Participant(subject) = &request.actor else {
            return Err(CallBindingError::InvalidRecord);
        };
        super::expiry::expire(tx, &binding, subject, now_ms, trace, true)?;
    }

    let mut started_at_ms = now_ms;
    let wait = Wait::read(tx, binding.id, &account, now_ms)?;
    if request.action == Action::Read {
        let status = match wait {
            Some(wait) => wait.state.status()?,
            None => KnockStatus::None,
        };
        return Ok(Answer::Status(status));
    }
    if let Some(wait) = wait {
        if matches!(wait.state, State::Waiting(_)) {
            tx.execute(
                "UPDATE call_waiting_room SET waiting_device=?1,
                 waiter_device=CASE WHEN waiter_notice='waiting' THEN ?1 END
                 WHERE binding_id=?2 AND account=?3 AND waiting_device<>?1",
                crate::db_params![
                    request.device.as_str(),
                    binding.id.to_string(),
                    account.as_str()
                ],
            )?;
            signal();
            return Ok(Answer::Status(wait.state.status()?));
        }
        if wait.denials >= MAX_DENIALS {
            return Ok(Answer::TooManyDenials);
        }
        if wait.oldest.is_some_and(|start| start > now_ms - WINDOW_MS) {
            return Ok(Answer::TooManyStarts);
        }
        // Starts stay in order when the clock steps back.
        started_at_ms = now_ms.max(wait.last.unwrap_or(now_ms));
    }

    let mut count = tx.query(
        "SELECT COUNT(*) FROM call_waiting_room WHERE binding_id=? AND state='waiting' AND expires_at_ms>?",
        crate::db_params![binding.id.to_string(), now_ms],
    )?;
    if count
        .next_row()
        .ok_or(CallBindingError::InvalidRecord)?
        .get::<i64>(0)?
        >= MAX_WAITING
    {
        return Ok(Answer::Full);
    }
    let expires = started_at_ms
        .checked_add(WAIT_MS)
        .ok_or(CallBindingError::InvalidTime)?;
    tx.execute(
        "INSERT INTO call_waiting_room
         (binding_id, account, state, changed_at_ms, waiting_device, expires_at_ms, last_wait_at_ms,
          waiter_notice, waiter_device, moderator_notice)
         VALUES (?1, ?2, 'waiting', ?3, ?4, ?5, ?6, 'waiting', ?4, 'waiting')
         ON CONFLICT (binding_id, account) DO UPDATE SET state='waiting',
         changed_at_ms=excluded.changed_at_ms, waiting_device=excluded.waiting_device,
         expires_at_ms=excluded.expires_at_ms, last_wait_at_ms=excluded.last_wait_at_ms,
         waiter_notice=excluded.waiter_notice, waiter_device=excluded.waiter_device,
         moderator_notice=excluded.moderator_notice,
         previous_wait_at_ms=call_waiting_room.last_wait_at_ms,
         oldest_wait_at_ms=call_waiting_room.previous_wait_at_ms",
        crate::db_params![
            binding.id.to_string(),
            account.as_str(),
            started_at_ms,
            request.device.as_str(),
            expires,
            started_at_ms
        ],
    )?;
    AuditTrailStore::append(
        tx,
        &AuditRecord::for_binding(
            now_ms,
            &binding,
            trace,
            CallAuditEvent::Knock {
                actor: request.actor,
            },
        )?,
    )?;
    signal();
    Ok(Answer::Status(State::Waiting(expires).status()?))
}

fn withdraw(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    account: &BareJid,
    now_ms: i64,
    trace: Option<TraceId>,
    actor: AuditActor,
    include_elapsed: bool,
) -> Result<(), CallBindingError> {
    let changed = tx.execute(
        "UPDATE call_waiting_room SET state='withdrawn', waiting_device=NULL, expires_at_ms=NULL,
         waiter_notice=NULL, waiter_device=NULL, moderator_notice='withdrawn',
         changed_at_ms=MAX(changed_at_ms, ?)
         WHERE binding_id=? AND account=? AND state='waiting' AND (expires_at_ms>? OR ?)",
        crate::db_params![
            now_ms,
            binding.id.to_string(),
            account.as_str(),
            now_ms,
            i64::from(include_elapsed)
        ],
    )?;
    if changed == 1 {
        AuditTrailStore::append(
            tx,
            &AuditRecord::for_binding(
                now_ms,
                binding,
                trace,
                CallAuditEvent::KnockWithdrawn {
                    actor,
                    subject: None,
                },
            )?,
        )?;
        signal();
    }
    Ok(())
}
