use uuid::Uuid;
use waddle_sfu::CallRoomOwner;
use waddle_xmpp::admin::call_fields;
use waddle_xmpp::admin::NS_ADMIN_CALLS_END_ALL;
use waddle_xmpp::commands::{Action, AllowedActions, Command, CommandResult, Note};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldOption, FieldType, FormType};
use waddle_xmpp::xep::xep0050::AdHocCommandCondition;
use waddle_xmpp::XmppError;

use super::{audit_command, inventory, storage_error};
use crate::audit_trail::{AccountSubject, AuditResult, OwnerCallCommand};
use crate::call_binding::{BindingId, CallBindingStore};
use crate::call_binding_authority::CallBindingAuthorityError;
use crate::db::{write_settled, Database, Settle};

pub(super) async fn handle(
    command: &Command,
    db: &Database,
    actor: AccountSubject,
) -> Result<CommandResult, XmppError> {
    match command.action {
        None | Some(Action::Execute) => prompt(command, db, actor).await,
        Some(Action::Complete) => submit(command, db, actor).await,
        _ => Err(XmppError::ad_hoc_command(
            AdHocCommandCondition::BadAction,
            None,
        )),
    }
}

async fn prompt(
    command: &Command,
    db: &Database,
    actor: AccountSubject,
) -> Result<CommandResult, XmppError> {
    if command.node == NS_ADMIN_CALLS_END_ALL {
        audit_command(
            db,
            actor,
            OwnerCallCommand::EndAllPrompt,
            AuditResult::Succeeded,
        )
        .await?;
        return Ok(prompt_with(
            command,
            Field::boolean(call_fields::CONFIRM, false)
                .with_label("End all live calls")
                .with_required(),
        ));
    }
    let calls = write_settled::<_, CallBindingAuthorityError, _>(db, move |tx| {
        let calls = inventory::live_calls(tx)?;
        OwnerCallCommand::EndPrompt {
            live_count: calls.len(),
        }
        .append(tx, crate::time::now_ms(), actor, AuditResult::Succeeded)?;
        Ok(Settle::Commit(calls))
    })
    .await
    .map_err(storage_error)?;
    if calls.is_empty() {
        return Ok(completed(command, "There are no live calls."));
    }
    let mut selection = Field::new(call_fields::BINDING_ID, FieldType::ListSingle)
        .with_label("Call")
        .with_required();
    for call in calls {
        let id = call.binding.to_string();
        let label = match call.owner {
            CallRoomOwner::MucRoom(room) => format!("{room} ({id})"),
            CallRoomOwner::Initiator(_) => format!("1:1 call ({id})"),
        };
        selection = selection.add_option(FieldOption::with_label(label, id));
    }
    Ok(prompt_with(command, selection))
}

fn prompt_with(command: &Command, field: Field) -> CommandResult {
    let form = DataForm::new(FormType::Form)
        .add_field(Field::form_type(&command.node))
        .add_field(field);
    CommandResult::Executing {
        form,
        session_id: command.session_id.clone().unwrap_or_default(),
        notes: vec![],
        actions: Some(AllowedActions::new(Action::Complete).with_complete()),
    }
}

fn submitted<'a>(command: &'a Command, field: &str) -> Option<&'a str> {
    let form = command.form.as_ref()?;
    if form.form_type != FormType::Submit
        || form
            .form_type_value()
            .is_some_and(|kind| kind != command.node)
    {
        return None;
    }
    let mut fields = form
        .fields
        .iter()
        .filter(|item| item.var.as_deref() == Some(field));
    let [value] = fields.next()?.values.as_slice() else {
        return None;
    };
    fields.next().is_none().then_some(value.as_str())
}

async fn submit(
    command: &Command,
    db: &Database,
    actor: AccountSubject,
) -> Result<CommandResult, XmppError> {
    let target = if command.node == NS_ADMIN_CALLS_END_ALL {
        if !matches!(submitted(command, call_fields::CONFIRM), Some("1" | "true")) {
            audit_command(
                db,
                actor,
                OwnerCallCommand::EndAll { requested_count: 0 },
                AuditResult::Refused,
            )
            .await?;
            return Err(XmppError::bad_request(Some(
                "Confirm ending all live calls".into(),
            )));
        }
        None
    } else {
        let Some(binding) = submitted(command, call_fields::BINDING_ID)
            .and_then(|value| Uuid::parse_str(value).ok())
            .map(BindingId::from_uuid)
        else {
            audit_command(
                db,
                actor,
                OwnerCallCommand::End {
                    binding_id: None,
                    call_id: None,
                    requested_count: 0,
                },
                AuditResult::Refused,
            )
            .await?;
            return Err(XmppError::bad_request(Some(
                "Select a live call binding".into(),
            )));
        };
        Some(binding)
    };
    let now = crate::time::now_ms();
    let count = write_settled::<_, CallBindingAuthorityError, _>(db, move |tx| {
        let binding = match target {
            Some(id) => CallBindingStore::binding_in(tx, id)?,
            None => None,
        };
        let (count, result) =
            if target.is_none() || binding.as_ref().is_some_and(|call| call.end.is_none()) {
                (
                    Some(CallBindingStore::request_owner_termination(
                        tx, target, &actor, now,
                    )?),
                    AuditResult::Succeeded,
                )
            } else {
                (None, AuditResult::Refused)
            };
        let event = match target {
            Some(binding_id) => OwnerCallCommand::End {
                binding_id: Some(binding_id),
                call_id: binding.as_ref().map(|call| &call.call_id),
                requested_count: count.unwrap_or_default(),
            },
            None => OwnerCallCommand::EndAll {
                requested_count: count.unwrap_or_default(),
            },
        };
        event.append(tx, now, actor, result)?;
        Ok(Settle::Commit(count))
    })
    .await
    .map_err(storage_error)?;
    let Some(count) = count else {
        return Err(XmppError::item_not_found(Some(
            "Live call binding not found".into(),
        )));
    };
    let text = match target {
        Some(_) if count == 0 => "Call is already ending.".to_owned(),
        Some(_) => "Call end requested.".to_owned(),
        None => format!("Call end requested for {count} live calls."),
    };
    Ok(completed(command, &text))
}

fn completed(command: &Command, text: &str) -> CommandResult {
    CommandResult::Completed {
        session_id: command.session_id.clone(),
        form: None,
        notes: vec![Note::info(text)],
    }
}
