//! Close a wait whose deadline has passed.

use jid::{BareJid, DomainPart, FullJid};
use opentelemetry::trace::TraceId;
use waddle_sfu::Identity;

use super::{refusal, signal, AccountStanding};
use crate::audit_trail::{
    AuditActor, AuditRecord, AuditService, AuditTrailStore, CallAuditEvent, CallParticipant,
};
use crate::call_binding::{BindingId, CallBinding, CallBindingError, CallBindingStore};
use crate::db::WriteTransaction;

/// What an elapsed wait comes to.
#[derive(Clone, Copy)]
pub(super) enum Ending {
    /// Nobody answered.
    Unanswered,
    /// The account needs no answer any more. This is not an admission.
    NoLongerHeld,
}

pub(super) fn close_elapsed(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    subject: &CallParticipant,
    now: i64,
    trace: Option<TraceId>,
    ending: Ending,
) -> Result<(), CallBindingError> {
    let account = match subject {
        CallParticipant::Member(subject) | CallParticipant::Visitor(subject) => &subject.account,
        CallParticipant::Guest(_) => return Err(CallBindingError::InvalidRecord),
    };
    let actor = AuditActor::Service(AuditService::WaitingRoom);
    let (sql, event) = match ending {
        Ending::Unanswered => (
            "UPDATE call_waiting_room SET state='expired', waiter_device=waiting_device,
             waiter_notice='unanswered', moderator_notice='expired', waiting_device=NULL,
             expires_at_ms=NULL, changed_at_ms=MAX(changed_at_ms, ?)
             WHERE binding_id=? AND account=? AND state='waiting' AND expires_at_ms<=?",
            CallAuditEvent::KnockExpired {
                actor,
                subject: subject.clone(),
            },
        ),
        Ending::NoLongerHeld => (
            "UPDATE call_waiting_room SET state='withdrawn', waiter_device=waiting_device,
             waiter_notice='granted', moderator_notice='withdrawn', waiting_device=NULL,
             expires_at_ms=NULL, changed_at_ms=MAX(changed_at_ms, ?)
             WHERE binding_id=? AND account=? AND state='waiting' AND expires_at_ms<=?",
            CallAuditEvent::KnockWithdrawn {
                actor,
                subject: Some(subject.clone()),
            },
        ),
    };
    if tx.execute(
        sql,
        crate::db_params![now, binding.id.to_string(), account.as_str(), now],
    )? == 1
    {
        AuditTrailStore::append(tx, &AuditRecord::for_binding(now, binding, trace, event)?)?;
        signal();
    }
    Ok(())
}

pub(crate) fn timeout(
    tx: &mut WriteTransaction<'_, '_>,
    id: BindingId,
    tenant: &DomainPart,
    device: FullJid,
    subject: Option<CallParticipant>,
    standing: Option<AccountStanding>,
    now: i64,
) -> Result<(), CallBindingError> {
    let Some(binding) = CallBindingStore::binding_in(tx, id)?
        .filter(|binding| binding.end.is_none() && binding.termination_requested_at_ms.is_none())
    else {
        return Ok(());
    };
    let account = device.to_bare();
    let held = match standing {
        None => true,
        Some(standing) => {
            let level = CallBindingStore::waiting_room(tx, &binding, tenant)?;
            refusal(tx, level, Some(id), &account, standing, true)?.is_some()
                || CallBindingStore::locked_in(tx, id)?
                || CallBindingStore::removed(tx, id, &Identity::from_jid(device))?
        }
    };
    let subject = match subject {
        Some(subject) => subject,
        None => original_subject(tx, id, &account)?,
    };
    let ending = if held {
        Ending::Unanswered
    } else {
        Ending::NoLongerHeld
    };
    close_elapsed(tx, &binding, &subject, now, None, ending)
}

// A wait keeps its audit identity when the account's home is no longer served.
fn original_subject(
    tx: &mut WriteTransaction<'_, '_>,
    binding: BindingId,
    account: &BareJid,
) -> Result<CallParticipant, CallBindingError> {
    let row = tx
        .query_one(
            "SELECT payload_json FROM audit_records WHERE kind='call' AND event_type='knock'
         AND binding_id=?1 AND (
             json_extract(payload_json, '$.actor.participant.member.account')=?2 OR
             json_extract(payload_json, '$.actor.participant.visitor.account')=?2)
         ORDER BY occurred_at_ms DESC LIMIT 1",
            crate::db_params![binding.to_string(), account.as_str()],
        )?
        .ok_or(CallBindingError::InvalidRecord)?;
    match serde_json::from_str(&row.get::<String>(0)?)
        .map_err(crate::audit_trail::AuditTrailError::from)?
    {
        CallAuditEvent::Knock {
            actor: AuditActor::Participant(subject),
        } => Ok(subject),
        _ => Err(CallBindingError::InvalidRecord),
    }
}
