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
//!    ([`crate::auth::session_endings`]). Each account waits at most
//!    [`SESSION_WAIT`] for the replicas, all accounts at once. An account
//!    that no serving replica confirmed (a replica that has not confirmed,
//!    or no replica holding a lease) is named in a `warn` note; the
//!    retirement stands and a replica ends the sessions when it next polls.
//!
//! ## Where the rows live
//!
//! The account rows and the ledger of retired JIDs live in the database of
//! the tenant the command is addressed to. The serving replicas, though, register their
//! leases and poll for requests only in the deployment database, and read a
//! request together with the ledger row it names. The command therefore
//! records the request, and a ledger row for the JID, in the deployment
//! database as well when the tenant has a database of its own, and waits
//! there.
//!
//! ## Authority
//!
//! The tenant is the one at the domain the command is addressed to (`to`; the
//! requester's own when absent). Only a configured administrator of that
//! tenant (its manifest `admins`, compared as exact bare JIDs by
//! [`crate::server::tenant_scope::TenantScope::admits_admin`]) may use the
//! command, and may be an account of another tenant this server hosts; a
//! holder of an affiliation on a Space is not one. A configured
//! administrator, and the requester's own account, cannot be retired through
//! it.
//!
//! ## Errors
//!
//! - `forbidden`: the requester is not a configured administrator of the
//!   addressed tenant, or a JID is at another domain than that tenant's.
//! - `not-allowed`: a JID is the requester's own account or a configured
//!   administrator's.
//! - `item-not-found`: a JID is neither a local account nor a retired one.
//!   XEP-0133's table names no condition for it; the standard stanza error
//!   is the one that fits, and nothing is retired.
//! - `bad-request`: a malformed submission.
//! - `internal-server-error`: a statement failed. A retirement that stands
//!   after a failed later step is repeated by submitting the form again: it
//!   changes nothing it already did.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use jid::BareJid;
use waddle_xmpp::commands::{CommandContext, CommandRegistry, CommandResult};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::xep::xep0050::{Action, AdHocCommandCondition, AllowedActions, Note, NoteType};
use waddle_xmpp::XmppError;

use crate::auth::directory::local_account_jid_exists;
use crate::auth::retirement::{
    jid_is_retired, retire_account, retirement_key_of, sweep_offline_spellings, RetireAccountError,
};
use crate::auth::session_endings::{
    await_session_endings, prune_session_endings, request_session_ending, SessionEndingRequest,
    SESSION_ENDING_LAPSE_GRACE, SESSION_ENDING_LEASE_TTL,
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
/// How long each account of a submission waits for the serving replicas to
/// confirm that they ended its sessions. The accounts wait at the same time,
/// so a submission takes about this long at most.
pub const SESSION_WAIT: Duration = Duration::from_secs(20);

// A replica that stopped renewing its lease is told from one that is slow
// only after its lease's lifetime and the grace; a shorter wait would report
// every stopped replica as pending.
const _: () = assert!(
    SESSION_WAIT.as_secs()
        > SESSION_ENDING_LEASE_TTL.as_secs() + SESSION_ENDING_LAPSE_GRACE.as_secs(),
    "the wait must outlast a lease's lifetime and the lapse grace"
);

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
    // The tenant is the one the command is addressed to; a configured
    // administrator of it may be an account of another tenant of this server.
    let Some(scope) = state.tenant_scope_for_command(ctx.iq.to(), &caller) else {
        return CommandResult::Error(XmppError::forbidden(Some(
            "Admin commands require a local account".to_owned(),
        )));
    };
    // A configured administrator of the tenant only: the owner of a Space is
    // not one, and may not retire the people who configured the tenant.
    if !scope.admits_admin(&caller) {
        return CommandResult::Error(XmppError::forbidden(Some(
            "Deleting accounts requires a configured administrator of the tenant".to_owned(),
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
        .any(|account| account.domain().as_str() != scope.tenant.as_str())
    {
        return CommandResult::Error(XmppError::forbidden(Some(
            "accountjids must be accounts of the addressed tenant's domain".to_owned(),
        )));
    }
    if accounts
        .iter()
        .any(|account| names_account(&caller, account))
    {
        return CommandResult::Error(XmppError::not_allowed(Some(
            "The requester's own account cannot be deleted".to_owned(),
        )));
    }
    if accounts.iter().any(|account| {
        scope
            .admins
            .jids()
            .iter()
            .any(|admin| names_account(admin, account))
    }) {
        return CommandResult::Error(XmppError::not_allowed(Some(
            "A configured administrator's account cannot be deleted".to_owned(),
        )));
    }
    let Some(runtime) = state.tenant_runtime_for_scope(&scope) else {
        return CommandResult::Error(XmppError::internal_server_error(Some(
            "no runtime for the tenant the command is addressed to".to_owned(),
        )));
    };
    // The tenant's database holds the accounts and the ledger. The replicas
    // read requests in the deployment database, which for a tenant with a
    // database of its own is another one.
    let databases = Databases {
        tenant: runtime.db.global(),
        deployment: state.db_pool.global(),
        separate: !Arc::ptr_eq(&runtime.db, &state.db_pool),
    };
    match all_known(&databases, &runtime, &accounts, scope.tenant.as_str()).await {
        Ok(None) => {}
        Ok(Some(error)) => return CommandResult::Error(error),
        Err(error) => {
            tracing::warn!(actor = %caller, %error, "operator account lookup failed");
            return CommandResult::Error(retire_error(&error));
        }
    }
    let notes = match delete_users(&databases, &accounts).await {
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

/// Whether `a` and `b` name one account, in the canonical form accounts are
/// kept under.
fn names_account(a: &BareJid, b: &BareJid) -> bool {
    match (retirement_key_of(a), retirement_key_of(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

/// The databases a retirement writes: the tenant's, and the deployment's,
/// where the replicas look for requests.
struct Databases<'a> {
    tenant: &'a Database,
    deployment: &'a Database,
    /// Whether the tenant has a database of its own.
    separate: bool,
}

/// `Some(item-not-found)` when an account of `accounts` is neither a local
/// account of the tenant nor retired. Nothing has been retired then.
async fn all_known(
    databases: &Databases<'_>,
    runtime: &crate::server::tenant_runtime::TenantRuntime,
    accounts: &[BareJid],
    tenant_domain: &str,
) -> Result<Option<XmppError>, DeleteError> {
    for account in accounts {
        let exists =
            local_account_jid_exists(runtime.db.global_actor(), account, tenant_domain).await?;
        // A retired account is known: submitting the form again finishes a
        // retirement that stopped after its commit.
        if !exists && !jid_is_retired(databases.tenant, account).await? {
            return Ok(Some(XmppError::item_not_found(Some(
                "accountjids names no account of this server".to_owned(),
            ))));
        }
    }
    Ok(None)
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
    #[error("the accounts could not be looked up")]
    Lookup(#[from] crate::auth::AuthError),
    #[error("the ledger of retired JIDs could not be read")]
    Ledger(#[from] crate::db::DatabaseError),
}

fn retire_error(error: &DeleteError) -> XmppError {
    match error {
        DeleteError::Retire(RetireAccountError::NotAnAccountJid) => {
            invalid_form("accountjids must be user accounts")
        }
        DeleteError::Retire(_)
        | DeleteError::SessionEnding(_)
        | DeleteError::Lookup(_)
        | DeleteError::Ledger(_) => XmppError::internal_server_error(Some(
            "the accounts were not all retired; submit the form again".to_owned(),
        )),
    }
}

/// Retire `accounts` in the tenant's database, ask every serving replica to
/// end their sessions, and sweep their offline stores. The notes report what
/// the retirement could not confirm; the retirement stands regardless.
async fn delete_users(
    databases: &Databases<'_>,
    accounts: &[BareJid],
) -> Result<Vec<Note>, DeleteError> {
    let session_db = databases.deployment;
    if let Err(error) = prune_session_endings(session_db).await {
        tracing::debug!(%error, "old session-ending rows were not removed");
    }
    let mut requests: Vec<SessionEndingRequest> = Vec::with_capacity(accounts.len());
    for account in accounts {
        retire_account(databases.tenant, account).await?;
        if databases.separate {
            // The replicas read a request together with the ledger row in
            // the database they poll.
            retire_account(session_db, account).await?;
        }
        requests.push(request_session_ending(session_db, account).await?);
    }
    // Every account waits on its own, and they wait together.
    let waits = requests
        .iter()
        .map(|request| await_session_endings(session_db, request, SESSION_WAIT));
    let mut unconfirmed = 0usize;
    let mut unreadable = 0usize;
    for outcome in futures::future::join_all(waits).await {
        match outcome {
            Ok(report) if report.confirmed() => {}
            Ok(_) => unconfirmed += 1,
            Err(_) => unreadable += 1,
        }
    }
    let mut unswept = 0usize;
    for account in accounts {
        if sweep_offline_spellings(databases.tenant, account)
            .await
            .is_err()
        {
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
                 ending their sessions, or none holds a lease: submit the form again",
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
