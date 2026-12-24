//! The durable admissions the owning tenant's mixer answers from.

use jid::FullJid;
use waddle_sfu::CallId;

use super::{decode_uuid, BindingId, CallBindingError, CallBindingStore};

/// A live call that admitted the requester and has no record of it leaving.
pub(crate) struct RelayAdmission {
    pub(crate) call: CallId,
    pub(crate) binding: BindingId,
    /// The SFU reported the requester in the call's media. Until then only
    /// the call's registration tells a pending admission from a hang-up.
    pub(crate) joined: bool,
}

// Keep pending admissions eligible without the seat accounting timeout. A
// departure only invalidates an admission of the same generation, and an
// older provider SID's departure does not invalidate a still-joined SID.
const RELAY_ADMISSIONS: &str = "
    SELECT binding.call_id, binding.binding_id, EXISTS (
        SELECT 1 FROM call_audit_participants AS media
        WHERE media.binding_id = admission.binding_id
          AND media.identity = admission.identity
          AND media.generation = admission.generation
          AND media.departed = 0 AND media.pending_join = 0
    )
    FROM call_sfu_bindings AS binding
    JOIN call_audit_admissions AS admission ON admission.binding_id = binding.binding_id
    WHERE binding.ended_at_ms IS NULL AND binding.termination_requested_at_ms IS NULL
      AND admission.identity = ?1
      AND admission.admission_revision = (
          SELECT MAX(latest.admission_revision)
          FROM call_audit_admissions AS latest
          WHERE latest.binding_id = binding.binding_id AND latest.identity = admission.identity
      )
      AND NOT EXISTS (
          SELECT 1 FROM call_admission AS decision
          WHERE decision.binding_id = binding.binding_id
            AND decision.account = ?2 AND decision.decision = 'removed'
      )
      AND (
          NOT EXISTS (
              SELECT 1 FROM call_audit_participants AS departed
              WHERE departed.binding_id = admission.binding_id
                AND departed.identity = admission.identity
                AND departed.generation = admission.generation
                AND departed.departed = 1
                AND departed.accepted_at_ms >= admission.admission_revision
          )
          OR EXISTS (
              SELECT 1 FROM call_audit_participants AS joined
              WHERE joined.binding_id = admission.binding_id
                AND joined.identity = admission.identity
                AND joined.generation = admission.generation
                AND joined.departed = 0 AND joined.pending_join = 0
          )
      )
    ORDER BY admission.admission_revision DESC, binding.binding_id DESC";

impl CallBindingStore {
    /// The live calls that admitted `sender`, latest admission first.
    pub(crate) async fn relay_admissions(
        &self,
        sender: &FullJid,
    ) -> Result<Vec<RelayAdmission>, CallBindingError> {
        let mut rows = self
            .db
            .guard()
            .await?
            .query(
                RELAY_ADMISSIONS,
                crate::db_params![sender.as_str(), sender.to_bare().as_str()],
            )
            .await?;
        let mut admissions = Vec::new();
        while let Some(row) = rows.next().await? {
            admissions.push(RelayAdmission {
                call: CallId::try_new(row.get::<String>(0)?)
                    .map_err(|_| CallBindingError::InvalidRecord)?,
                binding: BindingId::from_uuid(decode_uuid(&row.get::<String>(1)?)?),
                joined: row.get::<i64>(2)? != 0,
            });
        }
        Ok(admissions)
    }
}
