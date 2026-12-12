use serde::Serialize;
use uuid::Uuid;

use super::implementation::{insert_record, AuditKind, InsertRecord};
use super::{current_trace_id, AccountSubject, AuditActor, AuditResult, AuditTrailError};
use crate::call_binding::BindingId;
use crate::db::WriteTransaction;

#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "command")]
pub(crate) enum OwnerCallCommand {
    List {
        live_count: usize,
    },
    End {
        binding_id: BindingId,
        requested_count: u64,
    },
    EndAll {
        requested_count: u64,
    },
}

#[derive(Serialize)]
struct Payload {
    actor: AuditActor,
    result: AuditResult,
    #[serde(flatten)]
    command: OwnerCallCommand,
}

impl OwnerCallCommand {
    pub(crate) fn append(
        self,
        tx: &mut WriteTransaction<'_, '_>,
        occurred_at_ms: i64,
        actor: AccountSubject,
        result: AuditResult,
    ) -> Result<(), AuditTrailError> {
        let record_id = Uuid::new_v4();
        let event_type = match self {
            Self::List { .. } => "owner_calls_listed",
            Self::End { .. } => "owner_call_end_requested",
            Self::EndAll { .. } => "owner_calls_end_all_requested",
        };
        insert_record(
            tx,
            InsertRecord {
                record_id,
                occurred_at_ms,
                kind: AuditKind::Call,
                event_type,
                room: None,
                space: None,
                call_id: None,
                binding_id: None,
                payload_json: serde_json::to_string(&Payload {
                    actor: AuditActor::TenantOwner(actor),
                    result,
                    command: self,
                })?,
                correlation_id: record_id.to_string(),
                trace_id: current_trace_id(),
            },
        )
    }
}
