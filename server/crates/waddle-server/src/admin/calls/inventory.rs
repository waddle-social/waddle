use chrono::{DateTime, SecondsFormat, Utc};
use uuid::Uuid;
use waddle_sfu::CallRoomOwner;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};

use crate::call_binding::{BindingId, CallBindingError, ProviderId, ProviderKind};
use crate::db::{Row, WriteTransaction};

pub(super) struct LiveCall {
    pub(super) binding: BindingId,
    pub(super) owner: CallRoomOwner,
    started_at: DateTime<Utc>,
    participants: u64,
    provider: ProviderId,
    provider_kind: ProviderKind,
}

pub(super) fn live_calls(
    tx: &mut WriteTransaction<'_, '_>,
) -> Result<Vec<LiveCall>, CallBindingError> {
    let mut rows = tx.query(
        "SELECT b.binding_id, b.call_id, b.started_at_ms, p.provider_id, p.kind,
                (SELECT COUNT(*) FROM call_audit_participants AS a
                 WHERE a.binding_id = b.binding_id AND a.departed = 0 AND a.pending_join = 0)
         FROM call_sfu_bindings AS b JOIN call_sfu_providers AS p USING (provider_id)
         WHERE b.ended_at_ms IS NULL ORDER BY b.started_at_ms, b.binding_id",
        (),
    )?;
    std::iter::from_fn(|| rows.next_row())
        .map(|row| decode(&row))
        .collect()
}

fn decode(row: &Row) -> Result<LiveCall, CallBindingError> {
    let invalid = || CallBindingError::InvalidRecord;
    let uuid = |index| {
        let value = row.get::<String>(index)?;
        Uuid::parse_str(&value).map_err(|_| invalid())
    };
    Ok(LiveCall {
        binding: BindingId::from_uuid(uuid(0)?),
        owner: CallRoomOwner::parse(&row.get::<String>(1)?).ok_or_else(invalid)?,
        started_at: DateTime::from_timestamp_millis(row.get(2)?).ok_or_else(invalid)?,
        provider: ProviderId::from_uuid(uuid(3)?),
        provider_kind: match row.get::<String>(4)?.as_str() {
            "shared" => ProviderKind::Shared,
            "dedicated" => ProviderKind::Dedicated,
            _ => return Err(invalid()),
        },
        participants: u64::try_from(row.get::<i64>(5)?).map_err(|_| invalid())?,
    })
}

pub(super) fn result_form(calls: Vec<LiveCall>) -> DataForm {
    let mut form = DataForm::new(FormType::Result);
    for (var, label) in [
        ("binding_id", "Call binding"),
        ("kind", "Call type"),
        ("room", "Room"),
        ("started_at", "Started at (UTC)"),
        ("participant_count", "Participants"),
        ("sfu_kind", "SFU type"),
        ("sfu_id", "SFU ID"),
    ] {
        form = form.add_reported(Field::new(var, FieldType::TextSingle).with_label(label));
    }
    for call in calls {
        let (kind, room) = match call.owner {
            CallRoomOwner::MucRoom(room) => ("room", room.to_string()),
            CallRoomOwner::Initiator(_) => ("direct", String::new()),
        };
        form = form.add_item(vec![
            Field::text_single("binding_id", call.binding.to_string()),
            Field::text_single("kind", kind),
            Field::text_single("room", room),
            Field::text_single(
                "started_at",
                call.started_at.to_rfc3339_opts(SecondsFormat::Millis, true),
            ),
            Field::text_single("participant_count", call.participants.to_string()),
            Field::text_single("sfu_kind", call.provider_kind.as_str()),
            Field::text_single("sfu_id", call.provider.to_string()),
        ]);
    }
    form
}
