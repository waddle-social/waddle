//! Close a wait whose deadline has passed.

use jid::FullJid;
use opentelemetry::trace::TraceId;

use crate::audit_trail::{
    AuditActor, AuditRecord, AuditService, AuditTrailStore, CallAuditEvent, CallParticipant,
};
use crate::call_binding::{CallBinding, CallBindingError};
use crate::db::WriteTransaction;

pub(crate) fn expire(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    subject: &CallParticipant,
    now: i64,
    trace: Option<TraceId>,
) -> Result<Option<FullJid>, CallBindingError> {
    let account = match subject {
        CallParticipant::Member(subject) | CallParticipant::Visitor(subject) => &subject.account,
        CallParticipant::Guest(_) => return Err(CallBindingError::InvalidRecord),
    };
    let key = binding.id.to_string();
    let mut rows = tx.query(
        "SELECT waiting_device FROM call_waiting_room
         WHERE binding_id=? AND account=? AND state='waiting' AND expires_at_ms<=?",
        crate::db_params![&key, account.as_str(), now],
    )?;
    let Some(row) = rows.next_row() else {
        return Ok(None);
    };
    let device = row
        .get::<String>(0)?
        .parse()
        .map_err(|_| CallBindingError::InvalidRecord)?;
    tx.execute(
        "UPDATE call_waiting_room SET state='expired', waiting_device=NULL, expires_at_ms=NULL,
         changed_at_ms=MAX(changed_at_ms, ?) WHERE binding_id=? AND account=?",
        crate::db_params![now, key, account.as_str()],
    )?;
    AuditTrailStore::append(
        tx,
        &AuditRecord::for_binding(
            now,
            binding,
            trace,
            CallAuditEvent::KnockExpired {
                actor: AuditActor::Service(AuditService::WaitingRoom),
                subject: subject.clone(),
            },
        )?,
    )?;
    Ok(Some(device))
}
