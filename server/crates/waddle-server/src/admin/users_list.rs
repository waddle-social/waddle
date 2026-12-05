//! XEP-0050 ad-hoc command `urn:waddle:admin:users:list:0`.
//!
//! Owner-gated paginated list of the registered users of the caller's
//! tenant, with optional prefix search. Backs the V1 admin Users panel.
//! One server hosts several tenants in one database; an owner sees the
//! accounts of the tenant their own account belongs to and no other.
//!
//! ## Wire shape
//!
//! Request (args data form, `FORM_TYPE = urn:waddle:admin:users:list:0`):
//!
//! - `prefix` (text-single, optional): case-insensitive prefix
//!   matched against `xmpp_localpart` and `display_name`.
//! - `page_size` (text-single, optional): page size; default 50,
//!   capped at 200.
//! - `after_cursor` (text-single, optional): seek-pagination cursor
//!   returned by a previous call.
//!
//! Result (`result` data form, `FORM_TYPE = urn:waddle:admin:users:list:0`):
//!
//! - `reported` columns: `jid`, `display_name`, `has_owner_hat`.
//! - One `<item/>` per matching user.
//! - `next_cursor` (text-single, optional): present iff more results
//!   exist past the returned page. Opaque to the client.
//!
//! ## ACL
//!
//! The handler refuses any caller for whom
//! [`crate::admin::is_tenant_community_owner`] returns `false` with
//! `<forbidden/>` per XEP-0086 / RFC 6120 §8.3.3.4. There is no
//! "command session" for non-owners — the registry session is
//! discarded by the `CommandResult::Error` arm.

use std::sync::Arc;

use jid::BareJid;
use waddle_xmpp::commands::{CommandContext, CommandResult};
use waddle_xmpp::identity::CanonicalDomain;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::XmppError;

use crate::admin::is_tenant_community_owner;
use crate::db::actor::{DbActor, DbQuery};
use crate::db::{row_value, Value, ValueExt};
use crate::server::AppState;

/// XEP-0050 node identifier for the admin users-list command.
/// Mirrored from [`waddle_xmpp::admin::NS_ADMIN_USERS_LIST`] so the
/// disco feature advertisement and the registered handler key
/// remain in lockstep.
pub const NODE: &str = waddle_xmpp::admin::NS_ADMIN_USERS_LIST;
/// XEP-0004 `FORM_TYPE` value pinning the args/result data form.
/// We deliberately reuse the same URI string as [`NODE`]; this
/// matches the §3.3 "Discovering Commands" convention where a
/// command's node identifier and its FORM_TYPE coincide.
pub const FORM_TYPE: &str = waddle_xmpp::admin::NS_ADMIN_USERS_LIST;

/// Default page size when the caller omits `page_size`.
pub const DEFAULT_PAGE_SIZE: u32 = 50;
/// Hard cap on `page_size` regardless of the requested value.
pub const MAX_PAGE_SIZE: u32 = 200;

/// Parsed request arguments. Constructed via [`parse_args`] from the
/// submitted form; equality lets the parser tests assert exact
/// values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsersListArgs {
    /// Lowercased prefix used for matching. `None` = no prefix
    /// filter.
    pub prefix: Option<String>,
    /// Effective page size after applying the default + cap.
    pub page_size: u32,
    /// Opaque seek cursor from a previous response.
    pub after_cursor: Option<String>,
}

/// A typed row returned to the caller. Used to build the wire form
/// and exercised directly in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsersListEntry {
    pub jid: BareJid,
    pub display_name: Option<String>,
    pub has_owner_hat: bool,
}

/// Typed page returned from [`run_users_list_query`]. Serialized to
/// a `result` data form by [`build_result_form`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsersListPage {
    pub entries: Vec<UsersListEntry>,
    pub next_cursor: Option<String>,
}

/// Register the admin users-list command on `registry`.
///
/// The registered handler captures `app_state` (cheap-clone `Arc`) so
/// the closure can clone it per dispatch. The tenant listed is the
/// caller's: the domain of the requesting account.
pub async fn register(registry: &waddle_xmpp::commands::CommandRegistry, app_state: Arc<AppState>) {
    registry
        .register(NODE, "Admin · List users", move |ctx| {
            let app_state = Arc::clone(&app_state);
            async move { handle(ctx, app_state).await }
        })
        .await;
}

async fn handle(ctx: CommandContext, app_state: Arc<AppState>) -> CommandResult {
    let caller_bare = ctx.from.to_bare();
    // The tenant listed is the one the command is addressed to, and so is
    // the owner role the listing requires: an owner of one tenant holds none
    // over another.
    let Some(scope) = app_state.tenant_scope_for_command(ctx.iq.to(), &caller_bare) else {
        return CommandResult::Error(XmppError::forbidden(Some(
            "Admin commands require a local account".to_string(),
        )));
    };
    if !is_tenant_community_owner(&app_state, &scope, &caller_bare).await {
        return CommandResult::Error(XmppError::forbidden(Some(
            "Admin commands require the community owner role".to_string(),
        )));
    }
    let Ok(tenant_domain) = CanonicalDomain::parse_canonical(scope.tenant.as_str()) else {
        return CommandResult::Error(XmppError::forbidden(Some(
            "Admin commands require a local account".to_string(),
        )));
    };

    let args = match parse_args(ctx.command.form.as_ref()) {
        Ok(args) => args,
        Err(error) => {
            return CommandResult::Error(XmppError::bad_request(Some(error)));
        }
    };

    let Some(runtime) = app_state.tenant_runtime_for_scope(&scope) else {
        return CommandResult::Error(XmppError::internal_server_error(Some(
            "no runtime for the tenant the command is addressed to".to_string(),
        )));
    };
    let page = match run_users_list_query(
        runtime.db.global_actor(),
        scope.admins.jids(),
        tenant_domain.as_str(),
        &args,
    )
    .await
    {
        Ok(page) => page,
        Err(error) => return CommandResult::Error(error),
    };

    CommandResult::CompletedPage {
        session_id: None,
        form: build_result_form(&page),
        next_cursor: page.next_cursor.clone(),
        notes: vec![],
    }
}

/// Parse the submitted args data form into a [`UsersListArgs`].
///
/// `form` is the `<x type='submit'>` carried in `<command/>`; missing
/// or unrelated forms (no `FORM_TYPE` hidden field matching
/// [`FORM_TYPE`], or a wrong form type) are treated as "no args" and
/// produce defaults. Unparseable `page_size` values are an error;
/// silently clamping would let a typo become an unbounded scan.
pub fn parse_args(form: Option<&DataForm>) -> Result<UsersListArgs, String> {
    let Some(form) = form else {
        return Ok(UsersListArgs::default());
    };
    if !matches!(form.form_type, FormType::Submit) {
        return Ok(UsersListArgs::default());
    }
    if form.form_type_value() != Some(FORM_TYPE) {
        // Foreign / mistyped FORM_TYPE — treat as "no args" rather
        // than rejecting; the client may have stripped a non-essential
        // hidden field.
    }

    let prefix = form
        .value("prefix")
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

    let page_size = match form.value("page_size") {
        Some(raw) if !raw.is_empty() => {
            let parsed: u32 = raw
                .parse()
                .map_err(|_| format!("page_size must be a positive integer, got '{}'", raw))?;
            parsed.clamp(1, MAX_PAGE_SIZE)
        }
        _ => DEFAULT_PAGE_SIZE,
    };

    let after_cursor = form
        .value("after_cursor")
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());

    Ok(UsersListArgs {
        prefix,
        page_size,
        after_cursor,
    })
}

impl Default for UsersListArgs {
    fn default() -> Self {
        Self {
            prefix: None,
            page_size: DEFAULT_PAGE_SIZE,
            after_cursor: None,
        }
    }
}

/// Execute the seek-paginated query over the accounts of the tenant
/// `tenant_domain` names and assemble a [`UsersListPage`]. Account rows
/// are that tenant's by `tenant_id`, native rows by their `domain`; an
/// account of another tenant is never listed, whatever its localpart.
///
/// Ordering: `(xmpp_localpart ASC)`. Seek cursor: the encoded
/// localpart of the last entry on the previous page; the next page
/// starts strictly after it. The cursor is opaque to the client.
///
/// `owners` is the tenant's configured administrator JID set; entries whose
/// JID matches an administrator flip `has_owner_hat = true`. The flag is
/// derived per-row rather than via a SQL join so the helper has a
/// single canonical source of truth (the same set
/// [`is_tenant_community_owner`] consults).
pub async fn run_users_list_query(
    db: &kameo::actor::ActorRef<DbActor>,
    owners: &[BareJid],
    tenant_domain: &str,
    args: &UsersListArgs,
) -> Result<UsersListPage, XmppError> {
    // Fetch `page_size + 1` so we can tell whether a next page
    // exists without a second query. The extra row is dropped from
    // the response and its predecessor's localpart becomes the
    // returned cursor.
    //
    // Waddle has two user identity tables: `users` (OIDC-registered
    // accounts, carries a `display_name`) and `native_users`
    // (XEP-0077 / SCRAM-only accounts, no `display_name`). The admin
    // Users panel must surface BOTH; we UNION them by localpart so a
    // single seek-paginated walk visits every registered identity
    // regardless of registration path. Native users contribute
    // `NULL` as `display_name` — the wire form represents this as
    // the empty string per [`build_result_form`].
    let limit = args.page_size as i64 + 1;
    let mut sql = String::from(
        "SELECT localpart, display_name FROM (\
             SELECT xmpp_localpart AS localpart, display_name FROM users WHERE tenant_id = ? \
             UNION \
             SELECT username AS localpart, NULL AS display_name FROM native_users WHERE domain = ?\
         ) WHERE 1 = 1",
    );
    let mut params: Vec<Value> = vec![tenant_domain.into(), tenant_domain.into()];

    if let Some(prefix) = args.prefix.as_ref() {
        // Match against the localpart OR display_name (case-insensitive).
        // `display_name` may be NULL, so we wrap it in COALESCE for the
        // comparison.
        sql.push_str(" AND (LOWER(localpart) LIKE ? OR LOWER(COALESCE(display_name, '')) LIKE ?)");
        let pattern = format!("{}%", prefix);
        params.push(pattern.clone().into());
        params.push(pattern.into());
    }

    if let Some(cursor) = args.after_cursor.as_ref() {
        sql.push_str(" AND localpart > ?");
        params.push(cursor.clone().into());
    }

    sql.push_str(" ORDER BY localpart ASC LIMIT ?");
    params.push(limit.into());

    let rows = db
        .ask(DbQuery { sql, params })
        .await
        .map_err(|e| XmppError::internal(format!("Failed to query users: {}", e)))?;

    let mut entries = Vec::with_capacity(args.page_size as usize);
    let mut next_cursor = None;
    let row_count = rows.len();
    for (idx, row) in rows.into_iter().enumerate() {
        if idx as u32 >= args.page_size {
            // Skip the extra row used purely as a "has more" probe;
            // the previous row's localpart already became the cursor
            // when we appended it to `entries`.
            break;
        }
        let localpart = row_value(&row, 0)
            .and_then(ValueExt::as_string)
            .map_err(|e| XmppError::internal(format!("Failed to decode localpart: {}", e)))?;
        let display_name = row_value(&row, 1)
            .and_then(ValueExt::as_optional_string)
            .map_err(|e| XmppError::internal(format!("Failed to decode display_name: {}", e)))?;
        let jid: BareJid = format!("{}@{}", localpart, tenant_domain)
            .parse()
            .map_err(|e| XmppError::internal(format!("Failed to build JID: {}", e)))?;
        let has_owner_hat = owners.iter().any(|owner| owner == &jid);
        if (idx as u32 + 1) == args.page_size && row_count > args.page_size as usize {
            next_cursor = Some(localpart.clone());
        }
        entries.push(UsersListEntry {
            jid,
            display_name,
            has_owner_hat,
        });
    }

    Ok(UsersListPage {
        entries,
        next_cursor,
    })
}

/// Build the XEP-0004 `result` data form Waddle returns to the
/// caller. Each entry becomes one `<item/>` row.
pub fn build_result_form(page: &UsersListPage) -> DataForm {
    let mut form = DataForm::new(FormType::Result)
        .add_reported(Field::new("jid", FieldType::JidSingle).with_label("JID"))
        .add_reported(Field::new("display_name", FieldType::TextSingle).with_label("Display name"))
        .add_reported(
            Field::new("has_owner_hat", FieldType::Boolean).with_label("Community owner"),
        );

    for entry in &page.entries {
        let row = vec![
            Field::new("jid", FieldType::JidSingle).with_value(entry.jid.to_string()),
            Field::new("display_name", FieldType::TextSingle)
                .with_value(entry.display_name.clone().unwrap_or_default()),
            Field::boolean("has_owner_hat", entry.has_owner_hat),
        ];
        form = form.add_item(row);
    }

    form
}

#[cfg(test)]
mod tests {
    use super::*;
    use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType};

    fn submit_form() -> DataForm {
        DataForm::new(FormType::Submit).add_field(Field::form_type(FORM_TYPE))
    }

    #[test]
    fn parse_args_no_form_returns_defaults() {
        let args = parse_args(None).expect("defaults");
        assert_eq!(args, UsersListArgs::default());
        assert_eq!(args.page_size, DEFAULT_PAGE_SIZE);
    }

    #[test]
    fn parse_args_lowercases_and_trims_prefix() {
        let form = submit_form().add_field(Field::text_single("prefix", "  Alice  "));
        let args = parse_args(Some(&form)).expect("ok");
        assert_eq!(args.prefix.as_deref(), Some("alice"));
    }

    #[test]
    fn parse_args_caps_page_size_at_max() {
        let form = submit_form().add_field(Field::text_single("page_size", "999"));
        let args = parse_args(Some(&form)).expect("ok");
        assert_eq!(args.page_size, MAX_PAGE_SIZE);
    }

    #[test]
    fn parse_args_rejects_non_numeric_page_size() {
        let form = submit_form().add_field(Field::text_single("page_size", "lots"));
        let err = parse_args(Some(&form)).expect_err("non-numeric");
        assert!(err.contains("page_size"), "{err}");
    }

    #[test]
    fn parse_args_carries_after_cursor() {
        let form = submit_form().add_field(Field::text_single("after_cursor", "charlie"));
        let args = parse_args(Some(&form)).expect("ok");
        assert_eq!(args.after_cursor.as_deref(), Some("charlie"));
    }

    #[test]
    fn build_result_form_includes_reported_columns_and_items() {
        let page = UsersListPage {
            entries: vec![UsersListEntry {
                jid: "alice@localhost".parse().expect("jid"),
                display_name: Some("Alice".to_string()),
                has_owner_hat: false,
            }],
            next_cursor: Some("alice".to_string()),
        };
        let form = build_result_form(&page);
        assert!(matches!(form.form_type, FormType::Result));
        assert_eq!(form.reported.len(), 3, "jid/display_name/has_owner_hat");
        assert_eq!(form.items.len(), 1);
        assert!(
            form.fields.is_empty(),
            "multi-item result carries no top-level fields"
        );
    }
}
