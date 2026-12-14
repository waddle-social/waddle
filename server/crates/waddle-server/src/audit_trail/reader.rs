//! Call-only projection for the two tenant administration commands. The actor
//! and subject live inside the event, including the individual mute targets.
use jid::BareJid;
use serde::Serialize;
use uuid::Uuid;
use waddle_sfu::CallId;

use super::implementation::decode_uuid;
use super::{AuditResult, AuditTrailError, AuditTrailStore, CallAdmin, OwnerCallCommand};
use crate::call_binding::BindingId;
use crate::db::{Row, Rows, Value};

#[derive(Clone, Copy, Serialize)]
pub(crate) struct AuditCursor {
    pub occurred_at_ms: i64,
    pub record_id: Uuid,
}

#[derive(Serialize)]
pub(crate) struct AuditFilters {
    pub from_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub actor: Option<String>,
    pub subject: Option<String>,
    pub event_type: Option<String>,
    pub room: Option<BareJid>,
    pub call_id: Option<CallId>,
    pub binding_id: Option<BindingId>,
    pub after_cursor: Option<AuditCursor>,
    pub page_size: usize,
}

#[derive(Serialize)]
pub(crate) struct CallAuditRow {
    #[serde(flatten)]
    pub cursor: AuditCursor,
    pub event_type: String,
    pub room: Option<BareJid>,
    pub call_id: Option<CallId>,
    pub binding_id: Option<BindingId>,
    pub payload: serde_json::Value,
    pub correlation_id: String,
    pub trace_id: Option<String>,
}

fn decode(row: Row) -> Result<CallAuditRow, AuditTrailError> {
    Ok(CallAuditRow {
        cursor: AuditCursor {
            record_id: decode_uuid(&row.get::<String>(0)?)?,
            occurred_at_ms: row.get(1)?,
        },
        event_type: row.get(2)?,
        room: row
            .get::<Option<String>>(3)?
            .map(|jid| jid.parse())
            .transpose()
            .map_err(|_| AuditTrailError::InvalidRecord)?,
        call_id: row
            .get::<Option<String>>(4)?
            .map(CallId::try_new)
            .transpose()
            .map_err(|_| AuditTrailError::InvalidRecord)?,
        binding_id: row
            .get::<Option<String>>(5)?
            .map(|id| decode_uuid(&id).map(BindingId::from_uuid))
            .transpose()?,
        payload: serde_json::from_str(&row.get::<String>(6)?)?,
        correlation_id: row.get(7)?,
        trace_id: row.get(8)?,
    })
}

impl AuditTrailStore {
    /// Only the authorized command handler selects a tenant database. The
    /// operator sees no records unless the read itself has committed there.
    pub(crate) async fn read_call_page(
        &self,
        actor: CallAdmin,
        filters: AuditFilters,
        export: bool,
    ) -> Result<Vec<CallAuditRow>, AuditTrailError> {
        let (sql, params) = page_query(&filters);
        if matches!(actor, CallAdmin::TenantOwner(_)) {
            // A plain SELECT runs on the tenant reader pool, so a broad
            // actor or subject filter cannot monopolize the admission writer.
            return decode_page(self.db.guard().await?.query(&sql, params).await?);
        }
        self.db
            .write(move |tx| {
                let page = decode_page(tx.query(&sql, params)?)?;
                OwnerCallCommand::AuditRead {
                    filters: &filters,
                    export,
                }
                .append(
                    tx,
                    crate::time::now_ms(),
                    actor,
                    AuditResult::Succeeded,
                )?;
                Ok(page)
            })
            .await
    }
}

fn decode_page(mut rows: Rows) -> Result<Vec<CallAuditRow>, AuditTrailError> {
    std::iter::from_fn(|| rows.next_row()).map(decode).collect()
}

// Push indexed range, kind and exact column matches down to the store.
// Keep parameters separate from SQL, including all cursor components.
fn page_query(filters: &AuditFilters) -> (String, Vec<Value>) {
    let mut sql = String::from(
        "SELECT record_id, occurred_at_ms, event_type, room_jid, call_id, binding_id,
                payload_json, correlation_id, trace_id
         FROM audit_records WHERE kind = 'call' AND space_jid IS NULL",
    );
    let mut params = crate::db_params![];
    if let Some(from) = filters.from_ms {
        sql.push_str(" AND occurred_at_ms >= ?");
        params.push(from.into());
    }
    if let Some(until) = filters.until_ms {
        sql.push_str(" AND occurred_at_ms < ?");
        params.push(until.into());
    }
    if let Some(event_type) = &filters.event_type {
        sql.push_str(" AND event_type = ?");
        params.push(event_type.into());
    }
    if let Some(room) = &filters.room {
        sql.push_str(" AND room_jid = ?");
        params.push(room.to_string().into());
    }
    if let Some(call) = &filters.call_id {
        sql.push_str(" AND call_id = ?");
        params.push(call.as_str().into());
    }
    if let Some(binding) = filters.binding_id {
        sql.push_str(" AND binding_id = ?");
        params.push(binding.to_string().into());
    }
    if let Some(cursor) = filters.after_cursor {
        sql.push_str(" AND occurred_at_ms <= ? AND (occurred_at_ms < ? OR record_id < ?)");
        params.extend(crate::db_params![
            cursor.occurred_at_ms,
            cursor.occurred_at_ms,
            cursor.record_id.to_string()
        ]);
    }
    if let Some(actor) = &filters.actor {
        sql.push_str(
            " AND ? IN (
            json_extract(payload_json, '$.actor.tenant_owner.account'),
            json_extract(payload_json, '$.actor.deployment_operator'),
            json_extract(payload_json, '$.actor.service'),
            json_extract(payload_json, '$.actor.participant.member.account'),
            json_extract(payload_json, '$.actor.participant.visitor.account'),
            json_extract(payload_json, '$.actor.participant.guest.temporary_jid'),
            json_extract(payload_json, '$.actor.participant.guest.invitation'),
            json_extract(payload_json, '$.actor.participant.member.room_occupant.occupant_id'),
            json_extract(payload_json, '$.actor.participant.visitor.room_occupant.occupant_id'),
            json_extract(payload_json, '$.actor.participant.guest.room_occupant.occupant_id'))",
        );
        params.push(actor.into());
    }
    if let Some(subject) = &filters.subject {
        // Match both single-subject events and each subject of a mute-all.
        sql.push_str(
            " AND EXISTS (
            SELECT 1 FROM json_each(CASE WHEN event_type = 'host_mute_all'
                THEN json_extract(audit_records.payload_json, '$.targets')
                ELSE json_array(json(audit_records.payload_json)) END) AS t
            WHERE ? IN (
                json_extract(t.value, '$.subject.member.account'),
                json_extract(t.value, '$.subject.visitor.account'),
                json_extract(t.value, '$.subject.guest.temporary_jid'),
                json_extract(t.value, '$.subject.guest.invitation'),
                json_extract(t.value, '$.subject.member.room_occupant.occupant_id'),
                json_extract(t.value, '$.subject.visitor.room_occupant.occupant_id'),
                json_extract(t.value, '$.subject.guest.room_occupant.occupant_id')))",
        );
        params.push(subject.into());
    }
    sql.push_str(" ORDER BY occurred_at_ms DESC, record_id DESC LIMIT ?");
    params.push((filters.page_size + 1).into());
    (sql, params)
}
