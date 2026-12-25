//! The waiting-room gate and the accounts admitted for one call.

pub(crate) mod delivery;
pub(crate) mod expiry;
pub(crate) mod knock;
pub(crate) mod moderation;

use jid::{BareJid, DomainPart};
use opentelemetry::trace::TraceId;
use tokio::sync::Notify;
use waddle_sfu::{CallRoomOwner, Identity};
use waddle_xmpp::muc::WaitingRoomLevel;

use crate::audit_trail::{
    AuditActor, AuditRecord, AuditTrailStore, AuthorizedParticipant, CallAuditEvent,
};
use crate::call_binding::{
    BindingId, CallBinding, CallBindingError, CallBindingStore, CallWaitingRoom,
};
use crate::db::WriteTransaction;

/// Wakes notice delivery. A transition signals just before it commits, so a
/// pass can miss it; the next tick finds it.
pub(crate) static NOTICE_WAKE: Notify = Notify::const_new();

pub(crate) fn signal() {
    NOTICE_WAKE.notify_waiters();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountStanding {
    Moderator,
    OwnTenant,
    LastingRole,
    None,
}

/// A room request carries its account standing. A direct call has no room
/// or standing.
#[derive(Debug, Clone, Copy)]
pub enum AdmissionGate {
    Direct,
    Room(AccountStanding),
}

#[derive(Debug, Clone, Copy)]
pub struct AdmissionRequest<'a> {
    pub identities: &'a [Identity],
    pub gate: AdmissionGate,
}

#[cfg(any(test, feature = "test-support"))]
impl<'a> AdmissionRequest<'a> {
    pub(crate) fn fixture(call: &waddle_sfu::CallId, identities: &'a [Identity]) -> Self {
        let gate = match CallRoomOwner::parse(call.as_str()) {
            Some(CallRoomOwner::MucRoom(_)) => AdmissionGate::Room(AccountStanding::Moderator),
            _ => AdmissionGate::Direct,
        };
        Self { identities, gate }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WaitingRoomRefusal {
    #[error("You need a moderator to admit you.")]
    KnockRequired,
    #[error("The waiting room prevents you from starting this call.")]
    HeldBeforeStart,
    #[error("Only room moderators can join this call.")]
    RoomNotOnRecord,
}

impl AdmissionGate {
    pub(crate) fn check(
        self,
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        tenant: &DomainPart,
        identities: &[Identity],
        live: bool,
    ) -> Result<(), CallBindingError> {
        match (self, CallRoomOwner::parse(binding.call_id.as_str())) {
            (Self::Direct, Some(CallRoomOwner::Initiator(_))) => Ok(()),
            (Self::Room(standing), Some(CallRoomOwner::MucRoom(_))) => {
                let level = CallBindingStore::waiting_room(tx, binding, tenant)?;
                for identity in identities {
                    if let Some(refusal) = refusal(
                        tx,
                        level,
                        Some(binding.id),
                        &identity.as_jid().to_bare(),
                        standing,
                        live && binding.termination_requested_at_ms.is_none(),
                    )? {
                        return Err(refusal.into());
                    }
                }
                Ok(())
            }
            _ => Err(CallBindingError::InvalidRecord),
        }
    }

    /// Record the account after a room credential updates its registration.
    pub(crate) fn remember(
        self,
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        participant: &AuthorizedParticipant,
        now_ms: i64,
        trace: Option<TraceId>,
    ) -> Result<(), CallBindingError> {
        if matches!(self, Self::Room(_)) {
            let device = participant.identity.as_jid();
            let account = device.to_bare();
            let key = binding.id.to_string();
            let closed = tx.execute(
                "UPDATE call_waiting_room SET state='admitted',
                 waiter_notice=CASE WHEN waiting_device<>?1 THEN 'granted' END,
                 waiter_device=CASE WHEN waiting_device<>?1 THEN waiting_device END,
                 moderator_notice='withdrawn', waiting_device=NULL, expires_at_ms=NULL,
                 changed_at_ms=MAX(changed_at_ms, ?2)
                 WHERE binding_id=?3 AND account=?4 AND state='waiting'",
                crate::db_params![device.as_str(), now_ms, &key, account.as_str()],
            )?;
            if closed == 1 {
                AuditTrailStore::append(
                    tx,
                    &AuditRecord::for_binding(
                        now_ms,
                        binding,
                        trace,
                        CallAuditEvent::KnockWithdrawn {
                            actor: AuditActor::Participant(participant.subject.clone()),
                            subject: None,
                        },
                    )?,
                )?;
                signal();
                return Ok(());
            }
            // The wait may have ended a moment ago. Moderators are still owed
            // its end, and so is another device that was told to wait.
            let changed = tx.execute(
                "INSERT INTO call_waiting_room (binding_id, account, state, changed_at_ms)
                 VALUES (?, ?, 'admitted', ?) ON CONFLICT (binding_id, account) DO UPDATE SET
                 state='admitted',
                 waiter_device=CASE WHEN state='withdrawn' THEN waiter_device END,
                 waiter_notice=CASE WHEN state='withdrawn' THEN waiter_notice END,
                 moderator_notice=CASE WHEN moderator_notice IS NOT NULL THEN 'withdrawn' END,
                 changed_at_ms=CASE WHEN waiter_notice IS NULL AND moderator_notice IS NULL
                                    THEN MAX(changed_at_ms, excluded.changed_at_ms)
                                    ELSE changed_at_ms END
                 WHERE call_waiting_room.state<>'admitted'",
                crate::db_params![key, account.as_str(), now_ms],
            )?;
            if changed != 0 {
                signal();
            }
        }
        Ok(())
    }
}

pub(crate) fn refusal(
    tx: &mut WriteTransaction<'_, '_>,
    level: CallWaitingRoom,
    binding: Option<BindingId>,
    account: &BareJid,
    standing: AccountStanding,
    live: bool,
) -> Result<Option<WaitingRoomRefusal>, CallBindingError> {
    let held = match (level, standing) {
        (CallWaitingRoom::NotARoomCall, _) => return Ok(None),
        (_, AccountStanding::Moderator) => return Ok(None),
        (CallWaitingRoom::RoomNotOnRecord, _) => {
            return Ok(Some(WaitingRoomRefusal::RoomNotOnRecord));
        }
        (CallWaitingRoom::Level(WaitingRoomLevel::Off), _) => false,
        (CallWaitingRoom::Level(WaitingRoomLevel::Outsiders), standing) => {
            standing == AccountStanding::None
        }
        (CallWaitingRoom::Level(WaitingRoomLevel::Everyone), _) => true,
    };
    if !held {
        return Ok(None);
    }
    if let Some(binding) = binding {
        if admitted(tx, binding, account)? {
            return Ok(None);
        }
    }
    Ok(Some(if live {
        WaitingRoomRefusal::KnockRequired
    } else {
        WaitingRoomRefusal::HeldBeforeStart
    }))
}

pub(crate) fn admitted(
    tx: &mut WriteTransaction<'_, '_>,
    binding: BindingId,
    account: &BareJid,
) -> Result<bool, CallBindingError> {
    let mut rows = tx.query(
        "SELECT 1 FROM call_waiting_room WHERE binding_id=? AND account=? AND state='admitted'",
        crate::db_params![binding.to_string(), account.as_str()],
    )?;
    Ok(rows.next_row().is_some())
}
