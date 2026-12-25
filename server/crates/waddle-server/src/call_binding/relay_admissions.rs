//! The durable admissions the owning tenant's mixer answers from.

use jid::FullJid;
use waddle_sfu::CallId;

use super::{decode_uuid, BindingId, CallBindingError, CallBindingStore};

/// A live call that admitted the requester. Whether the requester is still in
/// it is for the call's registry to say.
pub(crate) struct RelayAdmission {
    pub(crate) call: CallId,
    pub(crate) binding: BindingId,
}

const RELAY_ADMISSIONS: &str = "
    SELECT binding.call_id, binding.binding_id
    FROM call_sfu_bindings AS binding
    JOIN call_audit_admissions AS admission ON admission.binding_id = binding.binding_id
    WHERE binding.ended_at_ms IS NULL AND binding.termination_requested_at_ms IS NULL
      AND admission.identity = ?1
      AND NOT EXISTS (
          SELECT 1 FROM call_admission AS decision
          WHERE decision.binding_id = binding.binding_id
            AND decision.account = ?2 AND decision.decision = 'removed'
      )
    GROUP BY binding.call_id, binding.binding_id
    ORDER BY MAX(admission.admission_revision) DESC, binding.binding_id DESC";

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
            });
        }
        Ok(admissions)
    }
}
