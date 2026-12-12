use uuid::Uuid;
use waddle_sfu::CallRoomOwner;
use waddle_xmpp::commands::{Action, AllowedActions, Command, CommandResult, Note};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldOption, FieldType, FormType};
use waddle_xmpp::xep::xep0050::AdHocCommandCondition;
use waddle_xmpp::XmppError;

use super::{inventory, unavailable, END_ALL};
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
        None | Some(Action::Execute) => prompt(command, db).await,
        Some(Action::Complete) => submit(command, db, actor).await,
        _ => Err(XmppError::ad_hoc_command(
            AdHocCommandCondition::BadAction,
            None,
        )),
    }
}

async fn prompt(command: &Command, db: &Database) -> Result<CommandResult, XmppError> {
    if command.node == END_ALL {
        return Ok(prompt_with(
            command,
            Field::boolean("confirm", false)
                .with_label("End all live calls")
                .with_required(),
        ));
    }
    let calls = write_settled::<_, CallBindingAuthorityError, _>(db, |tx| {
        Ok(Settle::Rollback(inventory::live_calls(tx)?))
    })
    .await
    .map_err(storage_error)?;
    if calls.is_empty() {
        return Ok(completed(command, "There are no live calls."));
    }
    let mut selection = Field::new("binding_id", FieldType::ListSingle)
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
    let target = if command.node == END_ALL {
        if !matches!(submitted(command, "confirm"), Some("1" | "true")) {
            return Err(XmppError::bad_request(Some(
                "Confirm ending all live calls".into(),
            )));
        }
        None
    } else {
        let binding = submitted(command, "binding_id")
            .and_then(|value| Uuid::parse_str(value).ok())
            .map(BindingId::from_uuid)
            .ok_or_else(|| XmppError::bad_request(Some("Select a live call binding".into())))?;
        Some(binding)
    };
    let now = crate::time::now_ms();
    let (live, count) = write_settled::<_, CallBindingAuthorityError, _>(db, move |tx| {
        let live = match target {
            Some(binding) => {
                CallBindingStore::binding_in(tx, binding)?.is_some_and(|call| call.end.is_none())
            }
            None => true,
        };
        let count = CallBindingStore::request_owner_termination(tx, target, &actor, now)?;
        let result = if live {
            AuditResult::Succeeded
        } else {
            AuditResult::Refused
        };
        let event = match target {
            Some(binding_id) => OwnerCallCommand::End {
                binding_id,
                requested_count: count,
            },
            None => OwnerCallCommand::EndAll {
                requested_count: count,
            },
        };
        event.append(tx, now, actor, result)?;
        Ok(Settle::Commit((live, count)))
    })
    .await
    .map_err(storage_error)?;
    if !live {
        return Err(XmppError::item_not_found(Some(
            "Live call binding not found".into(),
        )));
    }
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

fn storage_error(error: CallBindingAuthorityError) -> XmppError {
    tracing::warn!(%error, "tenant owner call end command failed");
    unavailable()
}
