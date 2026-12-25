//! Single-choice forms used by room call commands.

use waddle_xmpp::commands::{Action, AllowedActions, Command, CommandResult};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType};
use waddle_xmpp::xep::xep0050::AdHocCommandCondition;
use waddle_xmpp::XmppError;

pub(super) fn selection<'a>(
    command: &'a Command,
    field: &str,
) -> Result<Option<&'a str>, XmppError> {
    match command.action {
        None | Some(Action::Execute) => Ok(None),
        Some(Action::Complete) => submitted(command, field)
            .map(Some)
            .ok_or_else(|| XmppError::ad_hoc_command(AdHocCommandCondition::BadPayload, None)),
        _ => Err(XmppError::ad_hoc_command(
            AdHocCommandCondition::BadAction,
            None,
        )),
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

pub(super) fn prompt(command: Command, field: Field) -> CommandResult {
    CommandResult::Executing {
        session_id: command.session_id.unwrap_or_default(),
        form: DataForm::new(FormType::Form)
            .add_field(Field::form_type(&command.node))
            .add_field(field),
        actions: Some(AllowedActions::new(Action::Complete).with_complete()),
        notes: vec![],
    }
}
