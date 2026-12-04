//! XEP-0133 "Delete User" (`http://jabber.org/protocol/admin#delete-user`)
//! over XEP-0050 ad-hoc commands.
//!
//! This is how an account is retired (ADR-0020 D8, `auth::retirement`): the
//! running server retires the accounts, so no second process opens the
//! tenant's Turso file, which takes an exclusive lock.
//!
//! ## Wire shape (XEP-0133, Delete User)
//!
//! 1. `execute` without a form is answered `status='executing'` with a
//!    `form` carrying the hidden `FORM_TYPE` `http://jabber.org/protocol/admin`
//!    and a required `accountjids` `jid-multi` field.
//! 2. The `submit` of that form is answered `status='completed'`. Every
//!    account of the submission is then retired: its JID is recorded in the
//!    ledger of retired JIDs and never issued again, its rows are removed,
//!    and every serving replica ends its open sessions
//!    ([`crate::auth::session_endings`]). A replica that has not confirmed
//!    within [`SESSION_WAIT`] is named in a `warn` note; the retirement
//!    stands and the replica ends the sessions when it next polls.
//!
//! ## Errors
//!
//! `forbidden` for a requester who is not an owner of the tenant the account
//! belongs to, `bad-request` for a malformed submission or a JID that is not
//! a local account, `internal-server-error` when a statement failed. A
//! retirement that stands after a failed later step is repeated by
//! submitting the form again: it changes nothing it already did.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jid::BareJid;
use waddle_xmpp::commands::{CommandContext, CommandRegistry, CommandResult};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::xep::xep0050::{Action, AdHocCommandCondition, AllowedActions, Note, NoteType};
use waddle_xmpp::XmppError;

use crate::admin::is_tenant_community_owner;
use crate::auth::retirement::{retire_account, sweep_offline_spellings, RetireAccountError};
use crate::auth::session_endings::{
    await_session_endings, prune_session_endings, request_session_ending, SessionEndingRequest,
};
use crate::db::Database;
use crate::server::AppState;

/// XEP-0050 node of the command.
pub const NODE: &str = waddle_xmpp::admin::NS_ADMIN_DELETE_USER;
/// `FORM_TYPE` of XEP-0133's forms.
pub const FORM_TYPE: &str = waddle_xmpp::admin::NS_ADMIN;
/// The field that names the accounts.
const ACCOUNT_JIDS: &str = "accountjids";

/// The most accounts one submission may name; each waits for the replicas.
pub const MAX_ACCOUNTS: usize = 10;
/// How long one submission waits, in all, for the serving replicas to
/// confirm that they ended the accounts' sessions.
pub const SESSION_WAIT: Duration = Duration::from_secs(10);

/// Register the command on `registry`.
pub async fn register(registry: &CommandRegistry, app_state: Arc<AppState>) {
    registry
        .register(NODE, "Delete a User", move |ctx| {
            let app_state = Arc::clone(&app_state);
            async move { handle(ctx, &app_state).await }
        })
        .await;
}

async fn handle(ctx: CommandContext, state: &AppState) -> CommandResult {
    // ctx.from is the transport-bound authenticated JID, never the wire 'from'.
    let caller = ctx.from.to_bare();
    let Some(scope) = state.tenant_scope_for_account(&caller) else {
        return CommandResult::Error(XmppError::forbidden(Some(
            "Admin commands require a local account".to_owned(),
        )));
    };
    if !is_tenant_community_owner(state, &scope, &caller).await {
        return CommandResult::Error(XmppError::forbidden(Some(
            "Admin commands require the community owner role".to_owned(),
        )));
    }
    if matches!(ctx.command.action, Some(Action::Next | Action::Prev)) {
        return CommandResult::Error(XmppError::ad_hoc_command(
            AdHocCommandCondition::BadAction,
            Some("This command only supports execute and complete".to_owned()),
        ));
    }
    let Some(form) = ctx.command.form.as_ref() else {
        if ctx.command.action == Some(Action::Complete) {
            return CommandResult::Error(invalid_form("Complete requires a submitted form"));
        }
        return CommandResult::Executing {
            form: request_form(),
            session_id: ctx.command.session_id.unwrap_or_default(),
            notes: vec![],
            actions: Some(AllowedActions::new(Action::Complete).with_complete()),
        };
    };
    let accounts = match parse_accounts(form) {
        Ok(accounts) => accounts,
        Err(error) => return CommandResult::Error(error),
    };
    // Every account must be an account of the requester's own domain, which
    // belongs to the requester's tenant: an owner of one tenant holds no
    // authority over another's accounts, and a JID at a domain this server
    // does not serve names no account.
    if accounts
        .iter()
        .any(|account| account.domain() != caller.domain())
    {
        return CommandResult::Error(invalid_form(
            "accountjids must be accounts of the requester's domain",
        ));
    }
    let Some(runtime) = state.tenant_runtime_for_scope(&scope) else {
        return CommandResult::Error(XmppError::internal_server_error(Some(
            "no runtime for the tenant of the caller".to_owned(),
        )));
    };
    // The database of the tenant: it holds the accounts and the ledger.
    let db = runtime.db.global();
    let notes = match delete_users(db, &accounts).await {
        Ok(notes) => notes,
        Err(error) => {
            tracing::warn!(actor = %caller, %error, "operator account retirement failed");
            return CommandResult::Error(retire_error(&error));
        }
    };
    tracing::info!(actor = %caller, accounts = accounts.len(), "operator retired accounts");
    CommandResult::Completed {
        session_id: ctx.command.session_id,
        form: None,
        notes,
    }
}

fn request_form() -> DataForm {
    DataForm::new(FormType::Form)
        .with_title("Deleting a User")
        .add_instructions("Fill out this form to delete a user.")
        .add_field(Field::form_type(FORM_TYPE))
        .add_field(
            Field::new(ACCOUNT_JIDS, FieldType::JidMulti)
                .with_label("The Jabber ID(s) to delete")
                .with_required(),
        )
}

/// The accounts a submission names, without repeats, in canonical order.
fn parse_accounts(form: &DataForm) -> Result<Vec<BareJid>, XmppError> {
    if form.form_type != FormType::Submit || form.form_type_value() != Some(FORM_TYPE) {
        return Err(invalid_form("A matching submit FORM_TYPE is required"));
    }
    let jids = form
        .bare_jids(ACCOUNT_JIDS)
        .ok_or_else(|| invalid_form("accountjids is required"))?
        .map_err(|_| invalid_form("accountjids must be bare JIDs in canonical form"))?;
    let accounts: BTreeSet<BareJid> = jids.into_iter().collect();
    if accounts.is_empty() {
        return Err(invalid_form("accountjids names no account"));
    }
    if accounts.len() > MAX_ACCOUNTS {
        return Err(invalid_form("accountjids names too many accounts"));
    }
    if accounts.iter().any(|account| account.node().is_none()) {
        return Err(invalid_form("accountjids must be user accounts"));
    }
    Ok(accounts.into_iter().collect())
}

/// Why a deletion did not complete.
#[derive(Debug, thiserror::Error)]
enum DeleteError {
    #[error("the account was not retired")]
    Retire(#[from] RetireAccountError),
    #[error("ending the account's sessions was not requested")]
    SessionEnding(#[from] crate::auth::session_endings::SessionEndingError),
}

fn retire_error(error: &DeleteError) -> XmppError {
    match error {
        DeleteError::Retire(RetireAccountError::NotAnAccountJid) => {
            invalid_form("accountjids must be user accounts")
        }
        DeleteError::Retire(_) | DeleteError::SessionEnding(_) => XmppError::internal_server_error(
            Some("the accounts were not all retired; submit the form again".to_owned()),
        ),
    }
}

/// Retire `accounts` in `db`, ask every serving replica to end their
/// sessions, and sweep their offline stores. The notes report what the
/// retirement could not confirm; the retirement stands regardless.
async fn delete_users(db: &Database, accounts: &[BareJid]) -> Result<Vec<Note>, DeleteError> {
    if let Err(error) = prune_session_endings(db).await {
        tracing::debug!(%error, "old session-ending rows were not removed");
    }
    let mut requests: Vec<SessionEndingRequest> = Vec::with_capacity(accounts.len());
    for account in accounts {
        retire_account(db, account).await?;
        requests.push(request_session_ending(db, account).await?);
    }
    let deadline = Instant::now() + SESSION_WAIT;
    let mut unconfirmed = 0usize;
    let mut unreadable = 0usize;
    for request in &requests {
        let left = deadline.saturating_duration_since(Instant::now());
        match await_session_endings(db, request, left).await {
            Ok(report) if report.confirmed() => {}
            Ok(_) => unconfirmed += 1,
            Err(_) => unreadable += 1,
        }
    }
    let mut unswept = 0usize;
    for account in accounts {
        if sweep_offline_spellings(db, account).await.is_err() {
            unswept += 1;
        }
    }
    let mut notes = vec![Note::new(
        NoteType::Info,
        format!("Retired {} account(s)", accounts.len()),
    )];
    if unconfirmed + unreadable > 0 {
        notes.push(Note::new(
            NoteType::Warn,
            format!(
                "{} account(s) are retired, and the serving servers have not all confirmed \
                 ending their sessions: submit the form again",
                unconfirmed + unreadable
            ),
        ));
    }
    if unswept > 0 {
        notes.push(Note::new(
            NoteType::Warn,
            format!(
                "{unswept} account(s) are retired, and the messages their offline stores keep \
                 under other spellings of their JIDs were not all removed: submit the form again"
            ),
        ));
    }
    Ok(notes)
}

fn invalid_form(message: &str) -> XmppError {
    XmppError::bad_request(Some(message.to_owned()))
}
