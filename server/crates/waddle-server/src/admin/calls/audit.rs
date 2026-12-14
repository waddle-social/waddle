//! A single-stage query like the tenant user directory. Export uses the
//! same authorization, pagination and filters, with one JSON object per row.
use std::collections::HashMap;

use uuid::Uuid;
use waddle_sfu::CallId;
use waddle_xmpp::admin::NS_ADMIN_AUDIT_EXPORT;
use waddle_xmpp::commands::{Command, CommandResult};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::XmppError;

use super::unavailable;
use crate::audit_trail::{AuditCursor, AuditFilters, AuditTrailStore, CallAdmin, CallAuditRow};
use crate::call_binding::BindingId;
use crate::db::Database;

pub(super) async fn handle(
    command: &Command,
    db: &Database,
    actor: CallAdmin,
) -> Result<CommandResult, XmppError> {
    let export = command.node == NS_ADMIN_AUDIT_EXPORT;
    let filters = parse(command)
        .ok_or_else(|| XmppError::bad_request(Some("Invalid audit filters".into())))?;
    let page_size = filters.page_size;
    let mut rows = AuditTrailStore::new(db.clone())
        .read_call_page(actor, filters, export)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not read tenant audit trail");
            unavailable()
        })?;
    let more = rows.len() > page_size;
    rows.truncate(page_size);
    Ok(CommandResult::Completed {
        session_id: command.session_id.clone(),
        form: Some(result_form(rows, export, more)?),
        notes: vec![],
    })
}

// Reject ambiguous or misspelled filters. Otherwise an invalid export
// request could silently yield an entire tenant's history.
fn parse(command: &Command) -> Option<AuditFilters> {
    let mut fields = HashMap::new();
    if let Some(form) = &command.form {
        if form.form_type != FormType::Submit || form.is_multi_item() {
            return None;
        }
        for field in &form.fields {
            let name = field.var.as_deref()?;
            let [value] = field.values.as_slice() else {
                return None;
            };
            if value.is_empty()
                || value.len() > 3071
                || fields.insert(name, value.as_str()).is_some()
            {
                return None;
            }
        }
        if fields.remove("FORM_TYPE") != Some(command.node.as_str()) {
            return None;
        }
    }
    let after_cursor = if let Some(cursor) = fields.remove("after_cursor") {
        let (time, id) = cursor.split_once(':')?;
        Some(AuditCursor {
            occurred_at_ms: time.parse().ok()?,
            record_id: Uuid::parse_str(id).ok()?,
        })
    } else {
        None
    };
    let filters = AuditFilters {
        from_ms: fields.remove("from_ms").map(str::parse).transpose().ok()?,
        until_ms: fields.remove("until_ms").map(str::parse).transpose().ok()?,
        actor: fields.remove("actor").map(str::to_owned),
        subject: fields.remove("subject").map(str::to_owned),
        event_type: fields.remove("event_type").map(str::to_owned),
        room: fields.remove("room").map(str::parse).transpose().ok()?,
        call_id: fields
            .remove("call_id")
            .map(CallId::try_new)
            .transpose()
            .ok()?,
        binding_id: fields
            .remove("binding_id")
            .map(Uuid::parse_str)
            .transpose()
            .ok()?
            .map(BindingId::from_uuid),
        after_cursor,
        page_size: fields.remove("page_size").unwrap_or("25").parse().ok()?,
    };
    if !fields.is_empty()
        || !(1..=100).contains(&filters.page_size)
        || matches!((filters.from_ms, filters.until_ms), (Some(start), Some(end)) if start >= end)
    {
        return None;
    }
    Some(filters)
}

const COLUMNS: &[&str] = &[
    "record_id",
    "occurred_at_ms",
    "event_type",
    "room",
    "call_id",
    "binding_id",
    "payload_json",
    "correlation_id",
    "trace_id",
];

fn result_form(rows: Vec<CallAuditRow>, export: bool, more: bool) -> Result<DataForm, XmppError> {
    let mut form = DataForm::new(FormType::Result);
    let columns = if export {
        &["record_json"][..]
    } else {
        COLUMNS
    };
    for name in columns {
        form = form.add_reported(Field::new(*name, FieldType::TextSingle));
    }
    // XEP-0004 multi-item results cannot contain top-level fields. Each
    // row carries its own continuation so a client can resume mid-export.
    form = form.add_reported(Field::new("next_cursor", FieldType::TextSingle));
    let count = rows.len();
    for (index, row) in rows.into_iter().enumerate() {
        let cursor = if more || index + 1 < count {
            format!("{}:{}", row.cursor.occurred_at_ms, row.cursor.record_id)
        } else {
            String::new()
        };
        let values = if export {
            vec![serde_json::to_string(&row).map_err(|_| unavailable())?]
        } else {
            vec![
                row.cursor.record_id.to_string(),
                row.cursor.occurred_at_ms.to_string(),
                row.event_type,
                row.room.map(|room| room.to_string()).unwrap_or_default(),
                row.call_id.map(|call| call.to_string()).unwrap_or_default(),
                row.binding_id.map(|id| id.to_string()).unwrap_or_default(),
                row.payload.to_string(),
                row.correlation_id,
                row.trace_id.unwrap_or_default(),
            ]
        };
        form = form.add_item(
            columns
                .iter()
                .zip(values)
                .map(|(name, value)| Field::text_single(*name, value))
                .chain(std::iter::once(Field::text_single("next_cursor", cursor)))
                .collect(),
        );
    }
    Ok(form)
}
