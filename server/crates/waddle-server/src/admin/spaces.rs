//! Admin V2 — Spaces CRUD over XEP-0050 ad-hoc commands.
//!
//! Six owner-gated commands under `urn:waddle:admin:spaces:*`:
//!
//! - `list`   — paginated read of spaces (name/description/icon + counts).
//! - `create` — create a new space (name 1–80, optional description/icon).
//! - `update` — edit name/description/icon for an existing space.
//! - `delete` — destroy a space and cascade-destroy its channels.
//! - `members` — paginated read of a space's pubsub-affiliation roster.
//! - `set-role` — change a member's pubsub affiliation (owner/admin/member/none).
//!
//! All handlers follow the same shape as admin V1's `users_list`:
//!
//! 1. ACL-check via [`crate::admin::is_community_owner`].
//! 2. Parse the typed `<x type='submit'>` data form into a Rust struct.
//! 3. Delegate to the typed dependencies on `AppState`
//!    ([`crate::spaces_metadata::SpacesMetadataStore`] + the pubsub storage
//!    trait + the MUC room registry actor for cascade-destroy).
//! 4. Return a typed `<x type='result'>` data form.
//!
//! ## Vocabulary mapping
//!
//! The wire vocabulary for space membership (`owner`/`admin`/`member`) maps
//! onto XEP-0060 PubSub affiliations on the space's PubSub node (the space
//! JID is owned by [`crate::server::AppState::spaces_jid`] and the node name is
//! projected through the space JID's XEP-0106-escaped localpart). `owner` ↔
//! [`waddle_xmpp_core::pubsub::Affiliation::Owner`], `admin` ↔
//! [`waddle_xmpp_core::pubsub::Affiliation::Publisher`] (the highest read+write
//! tier short of Owner), `member` ↔
//! [`waddle_xmpp_core::pubsub::Affiliation::Member`], `none` removes the row.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use jid::BareJid;
use waddle_xmpp::commands::{CommandContext, CommandResult};
use waddle_xmpp::identity::CanonicalBareJid;
use waddle_xmpp::muc::room_actor::GetConfig;
use waddle_xmpp::muc::room_registry_actor::GetRoom;
use waddle_xmpp::pubsub::{Affiliation as PubSubAffiliation, PubSubItem};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::xep::xep0503::SpaceImage;
use waddle_xmpp::{ChannelInfo, ChannelType, XmppError};

use crate::admin::channels::{
    forget_extension_bot_room, parse_optional_bool, restore_channel_catalog_record,
};
use crate::admin::is_tenant_community_owner;
use crate::channel_space_links::ChannelSpaceLink;
use crate::db::s2s_spaces::FederatedSpaces;
use crate::permissions::host_grant::Enrollment;
use crate::permissions::{
    DeleteTuple, ListSubjects, Object, ObjectType, PermissionError, Relation, Subject, SubjectType,
    Tuple, WriteTuple,
};
use crate::server::tenant_runtime::TenantRuntime;
use crate::server::tenant_scope::{TenantKey, TenantScope};
use crate::server::xmpp_state::{delete_xmpp_channel, get_xmpp_channel};
use crate::server::AppState;
use crate::space_identity::{
    canonical_space_projection, space_jid_for_node, SpaceNode, SpaceProjectionError,
};
use crate::spaces_metadata::{SpaceMetadata, SpacesMetadataError};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// XEP-0050 node + XEP-0004 FORM_TYPE for `spaces:list`.
pub const NODE_LIST: &str = waddle_xmpp::admin::NS_ADMIN_SPACES_LIST;
/// XEP-0050 node + XEP-0004 FORM_TYPE for `spaces:create`.
pub const NODE_CREATE: &str = waddle_xmpp::admin::NS_ADMIN_SPACES_CREATE;
/// XEP-0050 node + XEP-0004 FORM_TYPE for `spaces:update`.
pub const NODE_UPDATE: &str = waddle_xmpp::admin::NS_ADMIN_SPACES_UPDATE;
/// XEP-0050 node + XEP-0004 FORM_TYPE for `spaces:delete`.
pub const NODE_DELETE: &str = waddle_xmpp::admin::NS_ADMIN_SPACES_DELETE;
/// XEP-0050 node + XEP-0004 FORM_TYPE for `spaces:members`.
pub const NODE_MEMBERS: &str = waddle_xmpp::admin::NS_ADMIN_SPACES_MEMBERS;
/// XEP-0050 node + XEP-0004 FORM_TYPE for `spaces:set-role`.
pub const NODE_SET_ROLE: &str = waddle_xmpp::admin::NS_ADMIN_SPACES_SET_ROLE;

/// Default page size when callers omit `page_size`.
pub const DEFAULT_PAGE_SIZE: u32 = 50;
/// Hard cap on `page_size` regardless of the requested value.
pub const MAX_PAGE_SIZE: u32 = 200;

/// Spec-mandated max length on a space name (1–80).
const MAX_NAME_LEN: usize = 80;

// ---------------------------------------------------------------------------
// Wire role vocabulary
// ---------------------------------------------------------------------------

/// Typed role vocabulary the wire commands accept on `set-role` and emit on
/// `members`. The mapping onto XEP-0060 affiliations is explicit so the
/// boundary never carries an untyped `String`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceRole {
    Owner,
    Admin,
    Member,
    None,
}

impl SpaceRole {
    /// Wire spelling matching the spec (`owner` / `admin` / `member` / `none`).
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
            Self::Member => "member",
            Self::None => "none",
        }
    }

    /// Parse from the wire spelling; returns `Err` for anything else so a
    /// typo doesn't silently demote a member.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "owner" => Ok(Self::Owner),
            "admin" => Ok(Self::Admin),
            "member" => Ok(Self::Member),
            "none" => Ok(Self::None),
            other => Err(format!(
                "role must be owner|admin|member|none, got '{other}'"
            )),
        }
    }

    /// Project onto the corresponding XEP-0060 PubSub affiliation. `None`
    /// has no on-the-wire affiliation equivalent — callers translate it to
    /// "remove the row" themselves before reaching storage.
    pub fn to_pubsub(self) -> PubSubAffiliation {
        match self {
            Self::Owner => PubSubAffiliation::Owner,
            Self::Admin => PubSubAffiliation::Publisher,
            Self::Member => PubSubAffiliation::Member,
            Self::None => PubSubAffiliation::None,
        }
    }

    /// Lift a PubSub affiliation into the wire role vocabulary. `Outcast`
    /// is collapsed to `None` because the spaces wire surface does not
    /// expose a banned tier (channels do).
    pub fn from_pubsub(aff: PubSubAffiliation) -> Self {
        match aff {
            PubSubAffiliation::Owner => Self::Owner,
            PubSubAffiliation::Publisher => Self::Admin,
            PubSubAffiliation::Member => Self::Member,
            PubSubAffiliation::PublishOnly => Self::Admin,
            PubSubAffiliation::None | PubSubAffiliation::Outcast => Self::None,
        }
    }
}

// ---------------------------------------------------------------------------
// Typed argument / result structs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpacesListArgs {
    pub prefix: Option<String>,
    pub page_size: u32,
    pub after_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceListEntry {
    pub space_jid: BareJid,
    pub space_node: SpaceNode,
    pub name: String,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    pub channel_count: u32,
    pub member_count: u32,
    /// Whether accounts at other servers may reach the Space.
    pub federated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpacesListResult {
    pub entries: Vec<SpaceListEntry>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacesCreateArgs {
    pub name: String,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    /// Whether accounts at other servers may reach the new Space; omitted
    /// leaves it closed to them.
    pub federated: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceRef {
    pub space_jid: BareJid,
    pub space_node: SpaceNode,
    pub name: String,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    /// Whether accounts at other servers may reach the Space.
    pub federated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacesUpdateArgs {
    pub space_jid: BareJid,
    pub space_node: Option<SpaceNode>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    /// Whether accounts at other servers may reach the Space; omitted
    /// keeps the setting.
    pub federated: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacesDeleteArgs {
    pub space_jid: BareJid,
    pub space_node: Option<SpaceNode>,
    pub confirm: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacesMembersArgs {
    pub space_jid: BareJid,
    pub space_node: Option<SpaceNode>,
    pub page_size: u32,
    pub after_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceMemberEntry {
    pub jid: BareJid,
    pub role: SpaceRole,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacesMembersResult {
    pub entries: Vec<SpaceMemberEntry>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacesSetRoleArgs {
    pub space_jid: BareJid,
    pub space_node: Option<SpaceNode>,
    pub member_jid: BareJid,
    pub role: SpaceRole,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacesSetRoleResult {
    pub member_jid: BareJid,
    pub role: SpaceRole,
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register all six spaces ad-hoc commands on `registry`.
pub async fn register(registry: &waddle_xmpp::commands::CommandRegistry, app_state: Arc<AppState>) {
    {
        let state = Arc::clone(&app_state);
        registry
            .register(NODE_LIST, "Admin · List spaces", move |ctx| {
                let state = Arc::clone(&state);
                async move { handle_list(ctx, state).await }
            })
            .await;
    }
    {
        let state = Arc::clone(&app_state);
        registry
            .register(NODE_CREATE, "Admin · Create space", move |ctx| {
                let state = Arc::clone(&state);
                async move { handle_create(ctx, state).await }
            })
            .await;
    }
    {
        let state = Arc::clone(&app_state);
        registry
            .register(NODE_UPDATE, "Admin · Update space", move |ctx| {
                let state = Arc::clone(&state);
                async move { handle_update(ctx, state).await }
            })
            .await;
    }
    {
        let state = Arc::clone(&app_state);
        registry
            .register(NODE_DELETE, "Admin · Delete space", move |ctx| {
                let state = Arc::clone(&state);
                async move { handle_delete(ctx, state).await }
            })
            .await;
    }
    {
        let state = Arc::clone(&app_state);
        registry
            .register(NODE_MEMBERS, "Admin · List space members", move |ctx| {
                let state = Arc::clone(&state);
                async move { handle_members(ctx, state).await }
            })
            .await;
    }
    {
        let state = Arc::clone(&app_state);
        registry
            .register(NODE_SET_ROLE, "Admin · Set space role", move |ctx| {
                let state = Arc::clone(&state);
                async move { handle_set_role(ctx, state).await }
            })
            .await;
    }
}

// ---------------------------------------------------------------------------
// Handler shells (ACL + parse + delegate + build response)
// ---------------------------------------------------------------------------

/// Boxed `CommandResult::Error` carrier so handler internals can return a
/// compact `Result` without tripping `clippy::result_large_err`.
type AdminErr = Box<CommandResult>;

/// The caller and the tenant the command administers: the tenant at the
/// domain the command is addressed to (its own when it names none), whose
/// community owner the caller must be. The caller is the session's
/// authenticated JID, never an address the stanza claims. An admin command
/// acts on that tenant's Spaces service only, in that tenant's runtime.
async fn caller_or_forbidden(
    ctx: &CommandContext,
    state: &AppState,
) -> Result<(BareJid, TenantScope), AdminErr> {
    let bare = ctx.from.to_bare();
    let forbidden = || {
        Box::new(CommandResult::Error(XmppError::forbidden(Some(
            "Admin commands require the community owner role".to_string(),
        ))))
    };
    let Some(scope) = state.tenant_scope_for_command(ctx.iq.to(), &bare) else {
        return Err(forbidden());
    };
    if !is_tenant_community_owner(state, &scope, &bare).await {
        return Err(forbidden());
    }
    Ok((bare, scope))
}

fn bad_request(text: impl Into<String>) -> AdminErr {
    Box::new(CommandResult::Error(XmppError::bad_request(Some(
        text.into(),
    ))))
}

fn internal_err(text: impl Into<String>) -> AdminErr {
    Box::new(CommandResult::Error(XmppError::internal(text.into())))
}

fn map_metadata_err(error: SpacesMetadataError) -> AdminErr {
    internal_err(format!("spaces metadata storage: {error}"))
}

async fn handle_list(ctx: CommandContext, state: Arc<AppState>) -> CommandResult {
    let scope = match caller_or_forbidden(&ctx, &state).await {
        Ok((_, scope)) => scope,
        Err(forbidden) => return *forbidden,
    };
    let args = match parse_list_args(ctx.command.form.as_ref()) {
        Ok(args) => args,
        Err(error) => return *bad_request(error),
    };
    match run_list(&state, &scope, &args).await {
        Ok(result) => CommandResult::CompletedPage {
            session_id: None,
            form: build_list_form(&result),
            next_cursor: result.next_cursor.clone(),
            notes: vec![],
        },
        Err(result) => *result,
    }
}

async fn handle_create(ctx: CommandContext, state: Arc<AppState>) -> CommandResult {
    let scope = match caller_or_forbidden(&ctx, &state).await {
        Ok((_, scope)) => scope,
        Err(forbidden) => return *forbidden,
    };
    let args = match parse_create_args(ctx.command.form.as_ref()) {
        Ok(args) => args,
        Err(error) => return *bad_request(error),
    };
    // Admin commands reach the server only from authenticated accounts of
    // this deployment, so the caller's domain is its account domain: the
    // one a privileged seed may name (ADR-0020 D8).
    let account_domain = ctx.from.domain().as_str().to_owned();
    match run_create(&state, &scope, &args, &account_domain).await {
        Ok(space) => CommandResult::Completed {
            session_id: None,
            form: Some(build_space_form(NODE_CREATE, &space)),
            notes: vec![],
        },
        Err(result) => *result,
    }
}

async fn handle_update(ctx: CommandContext, state: Arc<AppState>) -> CommandResult {
    let scope = match caller_or_forbidden(&ctx, &state).await {
        Ok((_, scope)) => scope,
        Err(forbidden) => return *forbidden,
    };
    let args = match parse_update_args(ctx.command.form.as_ref()) {
        Ok(args) => args,
        Err(error) => return *bad_request(error),
    };
    match run_update(&state, &scope, &args).await {
        Ok(space) => CommandResult::Completed {
            session_id: None,
            form: Some(build_space_form(NODE_UPDATE, &space)),
            notes: vec![],
        },
        Err(result) => *result,
    }
}

async fn handle_delete(ctx: CommandContext, state: Arc<AppState>) -> CommandResult {
    let scope = match caller_or_forbidden(&ctx, &state).await {
        Ok((_, scope)) => scope,
        Err(forbidden) => return *forbidden,
    };
    let args = match parse_delete_args(ctx.command.form.as_ref()) {
        Ok(args) => args,
        Err(error) => return *bad_request(error),
    };
    // As for `spaces:set-role`: the caller's domain is the deployment's
    // account domain, which tells the subscription records of accounts at
    // other servers that the deletion removes.
    let account_domain = ctx.from.domain().as_str().to_owned();
    match run_delete(&state, &scope, &args, &account_domain).await {
        Ok(()) => CommandResult::Completed {
            session_id: None,
            form: None,
            notes: vec![],
        },
        Err(result) => *result,
    }
}

async fn handle_members(ctx: CommandContext, state: Arc<AppState>) -> CommandResult {
    let scope = match caller_or_forbidden(&ctx, &state).await {
        Ok((_, scope)) => scope,
        Err(forbidden) => return *forbidden,
    };
    let args = match parse_members_args(ctx.command.form.as_ref()) {
        Ok(args) => args,
        Err(error) => return *bad_request(error),
    };
    match run_members(&state, &scope, &args).await {
        Ok(result) => CommandResult::CompletedPage {
            session_id: None,
            form: build_members_form(&result),
            next_cursor: result.next_cursor.clone(),
            notes: vec![],
        },
        Err(result) => *result,
    }
}

async fn handle_set_role(ctx: CommandContext, state: Arc<AppState>) -> CommandResult {
    let scope = match caller_or_forbidden(&ctx, &state).await {
        Ok((_, scope)) => scope,
        Err(forbidden) => return *forbidden,
    };
    let args = match parse_set_role_args(ctx.command.form.as_ref()) {
        Ok(args) => args,
        Err(error) => return *bad_request(error),
    };
    // Admin commands reach the server only from authenticated accounts of
    // this deployment, so the caller's domain is its account domain: the
    // one an owner or admin role may name beside the trusted homes
    // (ADR-0020 D8).
    let account_domain = ctx.from.domain().as_str().to_owned();
    match run_set_role(&state, &scope, &args, &account_domain).await {
        Ok(result) => CommandResult::Completed {
            session_id: None,
            form: Some(build_set_role_form(&result)),
            notes: vec![],
        },
        Err(result) => *result,
    }
}

// ---------------------------------------------------------------------------
// Argument parsers (XEP-0004 submit form → typed struct)
// ---------------------------------------------------------------------------

fn parse_optional_text(form: &DataForm, var: &str) -> Option<String> {
    form.value(var)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

fn parse_required_text(form: &DataForm, var: &str) -> Result<String, String> {
    parse_optional_text(form, var).ok_or_else(|| format!("'{var}' is required"))
}

/// A required bare-JID field, taken exactly under the identity profile
/// ([`DataForm::bare_jid`]): a spelling preparation would change is refused
/// rather than folded onto another space or member.
fn parse_required_bare_jid(form: &DataForm, var: &str) -> Result<BareJid, String> {
    form.bare_jid(var)
        .ok_or_else(|| format!("'{var}' is required"))?
        .map_err(|error| format!("'{var}' is not a bare JID in canonical form: {error}"))
}

fn parse_page_size(form: &DataForm) -> Result<u32, String> {
    match form.value("page_size") {
        Some(raw) if !raw.is_empty() => {
            let parsed: u32 = raw
                .parse()
                .map_err(|_| format!("page_size must be a positive integer, got '{raw}'"))?;
            Ok(parsed.clamp(1, MAX_PAGE_SIZE))
        }
        _ => Ok(DEFAULT_PAGE_SIZE),
    }
}

pub fn parse_list_args(form: Option<&DataForm>) -> Result<SpacesListArgs, String> {
    let Some(form) = form else {
        return Ok(SpacesListArgs {
            prefix: None,
            page_size: DEFAULT_PAGE_SIZE,
            after_cursor: None,
        });
    };
    if !matches!(form.form_type, FormType::Submit) {
        return Ok(SpacesListArgs {
            prefix: None,
            page_size: DEFAULT_PAGE_SIZE,
            after_cursor: None,
        });
    }
    let prefix = form
        .value("prefix")
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    let page_size = parse_page_size(form)?;
    let after_cursor = parse_optional_text(form, "after_cursor");
    Ok(SpacesListArgs {
        prefix,
        page_size,
        after_cursor,
    })
}

pub fn parse_create_args(form: Option<&DataForm>) -> Result<SpacesCreateArgs, String> {
    let form = form.ok_or_else(|| "spaces:create requires an args form".to_string())?;
    let name = parse_required_text(form, "name")?;
    validate_name(&name)?;
    let description = parse_optional_text(form, "description");
    let icon_url = parse_optional_text(form, "icon_url");
    let federated = parse_optional_bool(form, "federated")?;
    Ok(SpacesCreateArgs {
        name,
        description,
        icon_url,
        federated,
    })
}

pub fn parse_update_args(form: Option<&DataForm>) -> Result<SpacesUpdateArgs, String> {
    let form = form.ok_or_else(|| "spaces:update requires an args form".to_string())?;
    let space_jid = parse_required_bare_jid(form, "space_jid")?;
    let space_node = parse_optional_text(form, "space_node").map(SpaceNode::from);
    let name = parse_optional_text(form, "name");
    if let Some(ref name) = name {
        validate_name(name)?;
    }
    let description = parse_optional_text(form, "description");
    let icon_url = parse_optional_text(form, "icon_url");
    let federated = parse_optional_bool(form, "federated")?;
    Ok(SpacesUpdateArgs {
        space_jid,
        space_node,
        name,
        description,
        icon_url,
        federated,
    })
}

pub fn parse_delete_args(form: Option<&DataForm>) -> Result<SpacesDeleteArgs, String> {
    let form = form.ok_or_else(|| "spaces:delete requires an args form".to_string())?;
    let space_jid = parse_required_bare_jid(form, "space_jid")?;
    let space_node = parse_optional_text(form, "space_node").map(SpaceNode::from);
    let confirm = parse_required_text(form, "confirm")?;
    if confirm != "yes" {
        return Err("spaces:delete requires confirm='yes'".to_string());
    }
    Ok(SpacesDeleteArgs {
        space_jid,
        space_node,
        confirm,
    })
}

pub fn parse_members_args(form: Option<&DataForm>) -> Result<SpacesMembersArgs, String> {
    let form = form.ok_or_else(|| "spaces:members requires an args form".to_string())?;
    let space_jid = parse_required_bare_jid(form, "space_jid")?;
    let space_node = parse_optional_text(form, "space_node").map(SpaceNode::from);
    let page_size = parse_page_size(form)?;
    let after_cursor = parse_optional_text(form, "after_cursor");
    Ok(SpacesMembersArgs {
        space_jid,
        space_node,
        page_size,
        after_cursor,
    })
}

pub fn parse_set_role_args(form: Option<&DataForm>) -> Result<SpacesSetRoleArgs, String> {
    let form = form.ok_or_else(|| "spaces:set-role requires an args form".to_string())?;
    let space_jid = parse_required_bare_jid(form, "space_jid")?;
    let space_node = parse_optional_text(form, "space_node").map(SpaceNode::from);
    let member_jid = parse_required_bare_jid(form, "member_jid")?;
    let role_raw = parse_required_text(form, "role")?;
    let role = SpaceRole::parse(&role_raw)?;
    Ok(SpacesSetRoleArgs {
        space_jid,
        space_node,
        member_jid,
        role,
    })
}

fn validate_name(name: &str) -> Result<(), String> {
    let len = name.chars().count();
    if len == 0 {
        return Err("name must be at least 1 character".to_string());
    }
    if len > MAX_NAME_LEN {
        return Err(format!(
            "name must be at most {MAX_NAME_LEN} characters, got {len}"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Delegating handlers
// ---------------------------------------------------------------------------

fn now_unix_seconds() -> i64 {
    chrono::Utc::now().timestamp()
}

fn canonical_space_jid(
    spaces_jid: &BareJid,
    space_jid: &BareJid,
    space_node: Option<&SpaceNode>,
) -> Result<(SpaceNode, BareJid), AdminErr> {
    canonical_space_projection(spaces_jid, space_jid, space_node).map_err(|error| match error {
        SpaceProjectionError::WrongDomain => {
            bad_request("space_jid must belong to the spaces service")
        }
        SpaceProjectionError::MissingLocalpart => bad_request("space_jid must have a localpart"),
        SpaceProjectionError::InvalidNode(node) => {
            internal_err(format!("invalid space node '{node}'"))
        }
        SpaceProjectionError::MismatchedProjection => {
            bad_request("space_jid must match the space_node projection")
        }
    })
}

fn default_space_name(node: &SpaceNode) -> String {
    if node.as_str() == "general" {
        "General".to_string()
    } else {
        node.to_string()
    }
}

async fn run_list(
    state: &AppState,
    scope: &TenantScope,
    args: &SpacesListArgs,
) -> Result<SpacesListResult, AdminErr> {
    // The worked example of reading tenant-scoped storage through the
    // tenant's runtime (ADR-0022) rather than the deployment's `AppState`.
    let runtime = scope_runtime(state, scope)?;
    let metadata_by_node: HashMap<SpaceNode, SpaceMetadata> = runtime
        .spaces_metadata_store
        .list(&scope.spaces_jid)
        .await
        .map_err(map_metadata_err)?
        .into_iter()
        .map(|row| (row.space_node.clone(), row))
        .collect();

    let nodes = runtime
        .pubsub_storage
        .list_nodes(&scope.spaces_jid)
        .await
        .map_err(|e| internal_err(format!("pubsub list_nodes failed: {e}")))?;

    let mut rows: Vec<SpaceListEntry> = nodes
        .into_iter()
        .filter_map(|node| {
            let node = SpaceNode::from(node);
            let space_jid = space_jid_for_node(&scope.spaces_jid, &node)?;
            let metadata = metadata_by_node.get(&node);
            let name = metadata
                .map(|row| row.name.clone())
                .unwrap_or_else(|| default_space_name(&node));
            if args
                .prefix
                .as_deref()
                .is_some_and(|prefix| !name.to_lowercase().starts_with(prefix))
            {
                return None;
            }
            Some(SpaceListEntry {
                space_jid,
                space_node: node,
                name,
                description: metadata.and_then(|row| row.description.clone()),
                icon_url: metadata.and_then(|row| row.icon_url.clone()),
                channel_count: 0,
                member_count: 0,
                federated: false,
            })
        })
        .collect();

    rows.sort_by(|a, b| a.space_node.cmp(&b.space_node));
    if let Some(cursor) = args.after_cursor.as_deref() {
        rows.retain(|row| row.space_node.as_str() > cursor);
    }
    // The Space of an enrolled host-grant scope is left out: no grant of the
    // scope is a Space's, so no caller holds canonical standing on it, and
    // its counts would come from PubSub state the scope does not consult.
    if state
        .host_grants
        .enrolled()
        .settled_snapshot()
        .await
        .is_none()
    {
        return Err(internal_err("the host-grant authority is unavailable"));
    }
    // Keyed by this tenant's Spaces service: another tenant's Space of the
    // same name is not this one's, and a Space whose enrollment cannot be
    // told is left out as well.
    let enrolled = state.host_grants.enrolled();
    rows.retain(|row| {
        enrolled.space_at(&scope.spaces_jid, row.space_node.as_str()) == Enrollment::Unmanaged
    });

    let limit = args.page_size as usize;
    let total = rows.len();
    let mut entries = Vec::with_capacity(limit.min(total));

    for mut row in rows.into_iter().take(limit) {
        let (channel_count, member_count) =
            counts_for_space(&runtime, scope, &row.space_node).await?;
        row.channel_count = channel_count;
        row.member_count = member_count;
        row.federated = space_federated(&runtime, scope, &row.space_node).await?;
        entries.push(row);
    }

    let next_cursor = if total > limit {
        entries.last().map(|entry| entry.space_node.to_string())
    } else {
        None
    };
    Ok(SpacesListResult {
        entries,
        next_cursor,
    })
}

async fn counts_for_space(
    runtime: &TenantRuntime,
    scope: &TenantScope,
    node: &SpaceNode,
) -> Result<(u32, u32), AdminErr> {
    let items = runtime
        .pubsub_storage
        .get_items(&scope.spaces_jid, node, None, &[])
        .await
        .map_err(|e| internal_err(format!("pubsub get_items failed: {e}")))?;
    let affiliations = runtime
        .pubsub_storage
        .list_node_affiliations(&scope.spaces_jid, node)
        .await
        .map_err(|e| internal_err(format!("pubsub list_node_affiliations failed: {e}")))?;
    // A Space's items are its Channels' bookmarks and, at the reserved
    // XEP-0503 image ids, its avatar and banner metadata, which are not
    // Channels.
    let channels = items
        .iter()
        .filter(|item| SpaceImage::from_item_id(&item.id).is_none())
        .count();
    let channel_count = u32::try_from(channels).unwrap_or(u32::MAX);
    let member_count = u32::try_from(
        affiliations
            .iter()
            .filter(|(_, aff)| !matches!(aff, PubSubAffiliation::Outcast | PubSubAffiliation::None))
            .count(),
    )
    .unwrap_or(u32::MAX);
    Ok((channel_count, member_count))
}

/// Whether the Space `space_node` is the parent of the channel of the room
/// `room_jid`, read without changing anything. The channel's relations are
/// in the store of the tenant running the room's MUC service.
async fn space_is_channel_parent(
    state: &AppState,
    room_jid: &BareJid,
    channel_id: &str,
    space_node: &str,
) -> Result<bool, AdminErr> {
    state
        .room_permissions(room_jid)
        .map_err(|error| {
            internal_err(format!(
                "no authorization store for reading channel parent tuple: {error}"
            ))
        })?
        .list_relations(crate::permissions::ListRelations {
            subject: Subject::userset(SubjectType::Space, space_node, ""),
            object: Object::new(ObjectType::Channel, channel_id),
        })
        .await
        .map(|relations| relations.iter().any(|relation| relation.name == "parent"))
        .map_err(|error| {
            internal_err(format!(
                "permission actor failed reading channel parent tuple: {error}"
            ))
        })
}

async fn delete_channel_parent_tuple(
    state: &AppState,
    room_jid: &BareJid,
    channel_id: &str,
    space_node: &str,
) -> Result<bool, AdminErr> {
    let tuple = Tuple::new(
        Object::new(ObjectType::Channel, channel_id),
        Relation::new("parent"),
        Subject::userset(SubjectType::Space, space_node, ""),
    );
    let permissions = state.room_permissions(room_jid).map_err(|error| {
        internal_err(format!(
            "no authorization store for deleting channel parent tuple: {error}"
        ))
    })?;
    match permissions.delete_tuple(DeleteTuple { tuple }).await {
        Ok(()) => Ok(true),
        Err(kameo::error::SendError::HandlerError(PermissionError::TupleNotFound)) => Ok(false),
        Err(error) => Err(internal_err(format!(
            "permission actor failed deleting channel parent tuple: {error}"
        ))),
    }
}

async fn write_channel_parent_tuple(
    state: &AppState,
    room_jid: &BareJid,
    channel_id: &str,
    space_node: &str,
) -> Result<(), AdminErr> {
    let tuple = Tuple::new(
        Object::new(ObjectType::Channel, channel_id),
        Relation::new("parent"),
        Subject::userset(SubjectType::Space, space_node, ""),
    );
    let permissions = state.room_permissions(room_jid).map_err(|error| {
        internal_err(format!(
            "no authorization store for writing channel parent tuple: {error}"
        ))
    })?;
    match permissions.write_tuple(WriteTuple { tuple }).await {
        Ok(()) => Ok(()),
        Err(kameo::error::SendError::HandlerError(PermissionError::TupleAlreadyExists)) => Ok(()),
        Err(error) => Err(internal_err(format!(
            "permission actor failed writing channel parent tuple: {error}"
        ))),
    }
}

struct SpaceDeleteCleanup {
    room_jid: BareJid,
    channel_id: Option<String>,
    parent_tuple_deleted: bool,
    had_bookmark_item: bool,
    rollback_bookmark_item: Option<PubSubItem>,
    removed_link: Option<ChannelSpaceLink>,
}

async fn rollback_space_delete_cleanups(
    state: &AppState,
    service: SpaceService<'_>,
    cleanups: &[SpaceDeleteCleanup],
    space_node: &str,
    skip_rooms: &BTreeSet<BareJid>,
    skip_parent_tuple_rooms: &BTreeSet<BareJid>,
) {
    for cleanup in cleanups.iter().rev() {
        if skip_rooms.contains(&cleanup.room_jid) {
            continue;
        }
        let mut bookmark_available =
            cleanup.had_bookmark_item && !skip_parent_tuple_rooms.contains(&cleanup.room_jid);
        if !cleanup.had_bookmark_item {
            if let Some(item) = cleanup.rollback_bookmark_item.as_ref() {
                match service
                    .storage
                    .publish_item(service.spaces_jid, space_node, item, None, false)
                    .await
                {
                    Ok(_) => {
                        bookmark_available = true;
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            room = %cleanup.room_jid,
                            space_node = %space_node,
                            "spaces:delete rollback failed to restore missing channel bookmark",
                        );
                    }
                }
            }
        }
        if cleanup.parent_tuple_deleted && bookmark_available {
            if let Some(channel_id) = cleanup.channel_id.as_deref() {
                if write_channel_parent_tuple(state, &cleanup.room_jid, channel_id, space_node)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        room = %cleanup.room_jid,
                        space_node = %space_node,
                        "spaces:delete rollback failed to restore channel parent tuple",
                    );
                }
            }
        }
        if let Some(link) = cleanup.removed_link.as_ref() {
            let restored = match service_runtime(state, service) {
                Ok(runtime) => runtime
                    .channel_space_link_store
                    .set(link)
                    .await
                    .map_err(|error| error.to_string()),
                Err(_) => Err("no runtime for the Spaces service".to_string()),
            };
            if let Err(error) = restored {
                tracing::warn!(
                    error = %error,
                    room = %cleanup.room_jid,
                    space = %link.space_jid,
                    "spaces:delete rollback failed to restore channel-space link",
                );
            }
        }
    }
}

async fn restore_space_node_items(
    service: SpaceService<'_>,
    space_node: &str,
    items: &[(String, PubSubItem)],
    skip_rooms: &BTreeSet<BareJid>,
) -> BTreeSet<BareJid> {
    let mut failed_rooms = BTreeSet::new();
    for (item_id, item) in items.iter().rev() {
        if item_id
            .parse::<BareJid>()
            .is_ok_and(|room_jid| skip_rooms.contains(&room_jid))
        {
            continue;
        }
        if let Err(error) = service
            .storage
            .publish_item(service.spaces_jid, space_node, item, None, false)
            .await
        {
            tracing::warn!(
                error = %error,
                item_id = %item_id,
                space_node = %space_node,
                "spaces:delete rollback failed to restore PubSub item",
            );
            if let Ok(room_jid) = item_id.parse::<BareJid>() {
                failed_rooms.insert(room_jid);
            }
        }
    }
    failed_rooms
}

/// The runtime of the tenant `scope` administers.
fn scope_runtime(state: &AppState, scope: &TenantScope) -> Result<Arc<TenantRuntime>, AdminErr> {
    state
        .tenant_runtime_for_scope(scope)
        .ok_or_else(|| internal_err("no runtime for the administered tenant"))
}

/// The runtime of the tenant running the Spaces service `service`.
fn service_runtime(
    state: &AppState,
    service: SpaceService<'_>,
) -> Result<Arc<TenantRuntime>, AdminErr> {
    state
        .tenant_runtime_for_spaces_service(service.spaces_jid)
        .ok_or_else(|| {
            internal_err(format!(
                "no active tenant runs the Spaces service {}",
                service.spaces_jid
            ))
        })
}

/// The tenant whose channel catalog holds the rooms of the Spaces service
/// `service`: the tenant running it.
fn catalog_tenant(state: &AppState, service: SpaceService<'_>) -> Result<TenantKey, AdminErr> {
    state
        .tenant_key_for_spaces_service(service.spaces_jid)
        .ok_or_else(|| {
            internal_err(format!(
                "no active tenant runs the Spaces service {}",
                service.spaces_jid
            ))
        })
}

async fn rollback_channel_bookmark_item(
    state: &AppState,
    service: SpaceService<'_>,
    room_jid: &BareJid,
    channel_id: &str,
) -> Option<PubSubItem> {
    let Ok(catalog_tenant) = catalog_tenant(state, service) else {
        tracing::warn!(%room_jid, "spaces:delete rollback found no tenant for the Spaces service");
        return None;
    };
    let Ok(runtime) = service_runtime(state, service) else {
        tracing::warn!(%room_jid, "spaces:delete rollback found no runtime for the Spaces service");
        return None;
    };
    let catalog_snapshot = match get_xmpp_channel(
        runtime.db.global_actor().clone(),
        &catalog_tenant,
        channel_id,
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::warn!(%error, %room_jid, "spaces:delete rollback could not load channel catalog");
            return None;
        }
    };
    // Dormant channels still need a bookmark snapshot for rollback. A catalog
    // row is authoritative even when this node has no room actor.
    let config = if let Some(record) = catalog_snapshot.as_ref() {
        record.room_config()
    } else {
        let actor = runtime
            .room_registry
            .ask(GetRoom {
                room_jid: room_jid.clone(),
            })
            .await
            .ok()??;
        actor.ask(GetConfig).await.ok()?
    };
    let channel_type = channel_type_from_catalog_or_room_config(
        catalog_snapshot
            .as_ref()
            .map(|record| record.channel_type.as_str()),
        &config,
    );
    match waddle_xmpp::xep::build_channel_item(
        &ChannelInfo {
            id: channel_id.to_string(),
            name: config.name,
            channel_type,
        },
        service.muc_domain,
    ) {
        Ok(item) => Some(item),
        Err(error) => {
            tracing::warn!(
                error = %error,
                room = %room_jid,
                "spaces:delete rollback could not build missing channel bookmark",
            );
            None
        }
    }
}

fn channel_type_from_room_config(config: &waddle_xmpp::muc::RoomConfig) -> &'static str {
    if config.group_dm {
        waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM
    } else if config.forum {
        "forum"
    } else if config.moderated {
        "announcement"
    } else {
        "text"
    }
}

fn channel_type_from_catalog_or_room_config(
    catalog_channel_type: Option<&str>,
    config: &waddle_xmpp::muc::RoomConfig,
) -> String {
    catalog_channel_type
        .and_then(ChannelType::parse)
        .map(|channel_type| channel_type.as_str().to_string())
        .unwrap_or_else(|| channel_type_from_room_config(config).to_string())
}

async fn run_create(
    state: &AppState,
    scope: &TenantScope,
    args: &SpacesCreateArgs,
    account_domain: &str,
) -> Result<SpaceRef, AdminErr> {
    // Mint a fresh localpart for this space. Mirror the chat-side
    // convention of slugified-name + short-id by lowercasing+slugifying
    // the name and appending a short UUID tail.
    // A privileged seed names an account of this deployment's account
    // domain or of a trusted home of the S2S snapshot it runs (ADR-0020 D8);
    // a domain that yields no issuance policy refuses the creation before
    // anything is written.
    let issuance = crate::spaces_pubsub_seed::replica_seed_issuance(state, account_domain)
        .ok_or_else(|| internal_err("the account domain yields no owner seed issuance policy"))?;
    let runtime = scope_runtime(state, scope)?;
    let localpart = mint_space_localpart(&args.name);
    let domain = scope.spaces_jid.domain();
    let space_jid: BareJid = format!("{localpart}@{domain}")
        .parse()
        .map_err(|e| internal_err(format!("constructed space JID is invalid: {e}")))?;
    super::refuse_host_grant_space(state, &scope.spaces_jid, &localpart).await?;

    let now = now_unix_seconds();
    // Create the pubsub node that backs the space's channel list.
    let (node, created_node) = runtime
        .pubsub_storage
        .get_or_create_node(&scope.spaces_jid, &localpart)
        .await
        .map_err(|e| internal_err(format!("pubsub create node failed: {e}")))?;
    if let Err(error) = runtime
        .pubsub_storage
        .update_node_config(
            &scope.spaces_jid,
            &localpart,
            &waddle_xmpp::pubsub::NodeConfig::spaces_public(),
        )
        .await
    {
        if created_node {
            let _ = runtime
                .pubsub_storage
                .delete_node(&scope.spaces_jid, &localpart)
                .await;
        }
        return Err(internal_err(format!(
            "pubsub configure space node failed: {error}"
        )));
    }

    // Seed the tenant's administrators as PubSub owners on the new node so they can
    // administer it. Mirrors `spaces_pubsub_seed::seed_owners_on_node`.
    crate::spaces_pubsub_seed::seed_owners_on_node(
        &runtime.pubsub_storage,
        &scope.spaces_jid,
        &localpart,
        scope.admins.jids(),
        crate::spaces_pubsub_seed::OwnerSeedPolicy {
            issuance: &issuance,
            host_grants: &state.host_grants,
        },
    )
    .await;

    let space_node = SpaceNode::from(localpart.clone());
    let metadata = SpaceMetadata {
        space_jid: space_jid.clone(),
        space_node: space_node.clone(),
        name: args.name.clone(),
        description: args.description.clone(),
        icon_url: args.icon_url.clone(),
        created_at: now,
        updated_at: now,
    };
    if let Err(error) = runtime.spaces_metadata_store.upsert(&metadata).await {
        let _ = runtime
            .pubsub_storage
            .delete_node(&scope.spaces_jid, &localpart)
            .await;
        return Err(map_metadata_err(error));
    }

    let federated = args.federated.unwrap_or(false);
    if federated {
        if let Err(error) = set_space_federated(
            state,
            &runtime,
            scope,
            &space_node,
            node.created_at.timestamp_millis(),
            true,
        )
        .await
        {
            let _ = runtime.spaces_metadata_store.delete(&space_jid).await;
            let _ = runtime
                .pubsub_storage
                .delete_node(&scope.spaces_jid, &localpart)
                .await;
            return Err(error);
        }
    }

    Ok(SpaceRef {
        space_jid,
        space_node,
        name: args.name.clone(),
        description: args.description.clone(),
        icon_url: args.icon_url.clone(),
        federated,
    })
}

/// Whether the Space `node` of the tenant `scope` is open to other
/// servers: its `federated` setting is on for this very node.
async fn space_federated(
    runtime: &TenantRuntime,
    scope: &TenantScope,
    node: &SpaceNode,
) -> Result<bool, AdminErr> {
    let federated = FederatedSpaces::new(runtime.db.global().clone());
    let Some(enabled_for) = federated
        .enabled_for(&scope.spaces_jid, node.as_str())
        .await
        .map_err(|e| internal_err(format!("reading the Space's federated setting failed: {e}")))?
    else {
        return Ok(false);
    };
    let stored = runtime
        .pubsub_storage
        .get_node(&scope.spaces_jid, node)
        .await
        .map_err(|e| internal_err(format!("pubsub get_node failed: {e}")))?;
    Ok(stored.is_some_and(|stored| stored.created_at.timestamp_millis() == enabled_for))
}

/// Set the `federated` setting of the Space `node` of the tenant `scope`,
/// created at `node_created_at_ms`, as the Space's owner does through
/// PubSub: turning it off forgets the subscriptions of accounts at other
/// servers.
async fn set_space_federated(
    state: &AppState,
    runtime: &TenantRuntime,
    scope: &TenantScope,
    node: &SpaceNode,
    node_created_at_ms: i64,
    federated: bool,
) -> Result<(), AdminErr> {
    let serves = |address: &BareJid| {
        let domain = address.domain().as_str();
        domain == scope.muc_domain.as_str()
            || domain == scope.spaces_jid.domain().as_str()
            || state
                .tenant_resolver
                .tenant_for_account_domain(domain)
                .is_some()
    };
    let applied = crate::server::routes::websocket::s2s_spaces::apply_space_federated(
        runtime.db.global(),
        &runtime.pubsub_storage,
        &scope.spaces_jid,
        node.as_str(),
        node_created_at_ms,
        federated,
        &serves,
    )
    .await;
    if applied {
        Ok(())
    } else {
        Err(internal_err(
            "changing the Space's federated setting failed",
        ))
    }
}

fn mint_space_localpart(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    let base = if trimmed.is_empty() { "space" } else { trimmed };
    let tail = uuid::Uuid::new_v4().simple().to_string();
    let short_tail: String = tail.chars().take(8).collect();
    format!("{base}-{short_tail}")
}

async fn run_update(
    state: &AppState,
    scope: &TenantScope,
    args: &SpacesUpdateArgs,
) -> Result<SpaceRef, AdminErr> {
    let (node_name, space_jid) =
        canonical_space_jid(&scope.spaces_jid, &args.space_jid, args.space_node.as_ref())?;
    super::refuse_host_grant_space(state, &scope.spaces_jid, &node_name).await?;
    let runtime = scope_runtime(state, scope)?;
    let space_node = runtime
        .pubsub_storage
        .get_node(&scope.spaces_jid, &node_name)
        .await
        .map_err(|e| internal_err(format!("pubsub get_node failed: {e}")))?
        .ok_or_else(|| {
            Box::new(CommandResult::Error(XmppError::item_not_found(Some(
                format!("no space '{}'", args.space_jid),
            ))))
        })?;
    let existing = runtime
        .spaces_metadata_store
        .get_by_node(&scope.spaces_jid, &node_name)
        .await
        .map_err(map_metadata_err)?;

    let fallback_name = default_space_name(&node_name);
    let updated_name = args
        .name
        .clone()
        .or_else(|| existing.as_ref().map(|row| row.name.clone()))
        .unwrap_or(fallback_name);
    let updated_description = args
        .description
        .clone()
        .or_else(|| existing.as_ref().and_then(|row| row.description.clone()));
    let updated_icon_url = args
        .icon_url
        .clone()
        .or_else(|| existing.as_ref().and_then(|row| row.icon_url.clone()));

    let metadata = SpaceMetadata {
        space_jid: space_jid.clone(),
        space_node: node_name.clone(),
        name: updated_name.clone(),
        description: updated_description.clone(),
        icon_url: updated_icon_url.clone(),
        created_at: existing
            .as_ref()
            .map(|row| row.created_at)
            .unwrap_or_else(|| space_node.created_at.timestamp()),
        updated_at: now_unix_seconds(),
    };
    runtime
        .spaces_metadata_store
        .upsert(&metadata)
        .await
        .map_err(map_metadata_err)?;

    // Whether the Space is open to other servers is set as its owner sets
    // it through PubSub: the same store, and closing it forgets what remote
    // accounts subscribed.
    if let Some(federated) = args.federated {
        set_space_federated(
            state,
            &runtime,
            scope,
            &node_name,
            space_node.created_at.timestamp_millis(),
            federated,
        )
        .await?;
    }
    let federated = space_federated(&runtime, scope, &node_name).await?;

    Ok(SpaceRef {
        space_jid,
        space_node: node_name,
        name: updated_name,
        description: updated_description,
        icon_url: updated_icon_url,
        federated,
    })
}

/// `spaces:delete`: the Space is deleted and the rooms it holds are
/// destroyed ([`SpaceRooms::Destroy`]). It is the one deletion that
/// destroys rooms; one asked through PubSub only takes them out of the
/// Space ([`delete_space`]).
async fn run_delete(
    state: &AppState,
    scope: &TenantScope,
    args: &SpacesDeleteArgs,
    account_domain: &str,
) -> Result<(), AdminErr> {
    let (node_name, space_jid) =
        canonical_space_jid(&scope.spaces_jid, &args.space_jid, args.space_node.as_ref())?;
    super::refuse_host_grant_space(state, &scope.spaces_jid, &node_name).await?;
    let runtime = scope_runtime(state, scope)?;
    let service = SpaceService::of(&runtime, scope, account_domain);
    let lock = lock_deletion(state, service, &node_name).await?;
    let deleted = cascade_delete(
        state,
        service,
        &node_name,
        Some(&space_jid),
        SpaceRooms::Destroy,
    )
    .await;
    lock.release().await;
    deleted
}

/// Wait until no other deletion of the Space `node` runs, and hold that
/// until the answer is released ([`crate::db::s2s_spaces::lock_space_deletion`]):
/// two deletions of one Space never interleave, so one that fails never
/// puts back what it removed beside one that completed.
async fn lock_deletion(
    state: &AppState,
    service: SpaceService<'_>,
    node: &str,
) -> Result<crate::db::s2s_spaces::SpaceDeletionLock, AdminErr> {
    let runtime = service_runtime(state, service)?;
    crate::db::s2s_spaces::lock_space_deletion(runtime.db.global(), service.spaces_jid, node)
        .await
        .map_err(|e| internal_err(format!("the Space's deletion lock was not taken: {e}")))
}

/// The Spaces PubSub service a Space's deletion works on: its store, its
/// address, the MUC service whose rooms its items name, and the
/// deployment's account domain. `spaces:delete` uses the admin state's; a
/// PubSub request uses those of the WebSocket state it reached, which a
/// deployment builds from the same values.
#[derive(Clone, Copy)]
pub(crate) struct SpaceService<'a> {
    pub(crate) storage: &'a Arc<dyn waddle_xmpp::pubsub::PubSubStorage>,
    pub(crate) spaces_jid: &'a BareJid,
    pub(crate) muc_domain: &'a str,
    pub(crate) account_domain: &'a str,
}

impl<'a> SpaceService<'a> {
    /// The Spaces service of the tenant `scope`, stored in its `runtime`,
    /// for a deployment whose accounts are of `account_domain`.
    pub(crate) fn of(
        runtime: &'a TenantRuntime,
        scope: &'a TenantScope,
        account_domain: &'a str,
    ) -> Self {
        Self {
            storage: &runtime.pubsub_storage,
            spaces_jid: &scope.spaces_jid,
            muc_domain: scope.muc_domain.as_str(),
            account_domain,
        }
    }

    /// Whether `address` is of this deployment: an account of its account
    /// domain, or one of its MUC and Spaces services. Any other address a
    /// Space's subscriptions name is an account at another server.
    fn serves(&self, address: &BareJid) -> bool {
        let domain = address.domain().as_str();
        domain == self.account_domain
            || domain == self.muc_domain
            || domain == self.spaces_jid.domain().as_str()
    }
}

/// What a Space's deletion does with the rooms it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpaceRooms {
    /// They leave the Space and stand alone: each loses its parent grant
    /// on the Space, its link to it and its bookmark in it. A deletion
    /// asked through PubSub, by a session or by a remote owner.
    Unlink,
    /// They are destroyed, each with its catalog row: `spaces:delete`. A
    /// room is destroyed only where this Space was its parent, its parent
    /// grant on the Space found and removed by the deletion; any other
    /// room the Space names is unlinked.
    Destroy,
}

/// What became of a Space's deletion asked through PubSub (XEP-0060 §8.4),
/// by a session or by a remote owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpaceDeletion {
    /// The Space is gone, and the rooms it held stand alone.
    Deleted,
    /// No such node.
    NotFound,
    /// The Space, or a room in it, belongs to an enrolled host-grant scope.
    Refused,
    /// A store failed; what was changed before it was undone where it could
    /// be, and deleting the Space again completes it.
    Failed,
}

fn deletion_of(error: &CommandResult) -> SpaceDeletion {
    match error {
        CommandResult::Error(XmppError::Stanza {
            condition: waddle_xmpp::StanzaErrorCondition::NotAllowed,
            ..
        }) => SpaceDeletion::Refused,
        _ => SpaceDeletion::Failed,
    }
}

/// Delete the Space `node` as asked through PubSub, by whoever may delete
/// the node: a session's owner or a remote owner. The Space goes with what
/// named it, and its rooms stay, each taken out of it
/// ([`SpaceRooms::Unlink`]): their parent grants on it, their links to it
/// and their bookmarks in it go; the relations of the Space itself, its
/// metadata, and what S2S recorded for it go. Nothing is left behind that a
/// Space created again under the same name would inherit. Only
/// `spaces:delete` destroys rooms.
pub(crate) async fn delete_space(
    state: &AppState,
    service: SpaceService<'_>,
    node: &str,
) -> SpaceDeletion {
    match service.storage.get_node(service.spaces_jid, node).await {
        Ok(Some(_)) => {}
        Ok(None) => return SpaceDeletion::NotFound,
        Err(_) => return SpaceDeletion::Failed,
    }
    if let Err(error) = super::refuse_host_grant_space(state, service.spaces_jid, node).await {
        return deletion_of(&error);
    }
    let node_name = SpaceNode::from(node);
    let space_jid = space_jid_for_node(service.spaces_jid, &node_name);
    let lock = match lock_deletion(state, service, &node_name).await {
        Ok(lock) => lock,
        Err(_) => return SpaceDeletion::Failed,
    };
    // Read again under the lock: a deletion that held it may have deleted
    // the node meanwhile.
    let deletion = match service.storage.get_node(service.spaces_jid, node).await {
        Ok(Some(_)) => {
            match cascade_delete(
                state,
                service,
                &node_name,
                space_jid.as_ref(),
                SpaceRooms::Unlink,
            )
            .await
            {
                Ok(()) => SpaceDeletion::Deleted,
                Err(error) => {
                    tracing::warn!(
                        space_node = %node_name,
                        "PubSub deletion of a Space did not complete"
                    );
                    deletion_of(&error)
                }
            }
        }
        Ok(None) => SpaceDeletion::NotFound,
        Err(_) => SpaceDeletion::Failed,
    };
    lock.release().await;
    deletion
}

/// What became of taking the rooms out of a Space before its items are
/// purged through PubSub (XEP-0060 §8.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpaceUnlink {
    /// No room the Space's items name keeps a parent grant on it, or a link
    /// to it.
    Unlinked,
    /// The Space, or a room it names, belongs to an enrolled host-grant
    /// scope.
    Refused,
    /// A store failed; the items are still there, and purging again
    /// completes it.
    Failed,
}

/// Take every room the items of the Space `node` name out of the Space, as
/// retracting each item does: the room's parent grant on the Space and its
/// link to it go. The rooms themselves stay. Run before the items are
/// purged, so that a failure leaves the items that name what remains.
pub(crate) async fn unlink_space_rooms(
    state: &AppState,
    service: SpaceService<'_>,
    node: &str,
) -> SpaceUnlink {
    let unlinked = async {
        super::refuse_host_grant_space(state, service.spaces_jid, node).await?;
        let runtime = service_runtime(state, service)?;
        let items = service
            .storage
            .get_items(service.spaces_jid, node, None, &[])
            .await
            .map_err(|e| internal_err(format!("pubsub get_items failed: {e}")))?;
        // The Space's avatar and banner items name no room.
        let rooms: BTreeSet<BareJid> = items
            .iter()
            .filter(|stored| SpaceImage::from_item_id(&stored.id).is_none())
            .filter_map(|stored| stored.id.parse::<BareJid>().ok())
            .collect();
        for room_jid in &rooms {
            super::refuse_host_grant_room(state, room_jid).await?;
        }
        for room_jid in &rooms {
            if let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(room_jid) {
                delete_channel_parent_tuple(state, room_jid, &channel_id, node).await?;
            }
            let link = runtime
                .channel_space_link_store
                .get(room_jid)
                .await
                .map_err(|e| internal_err(format!("channel-space link storage: {e}")))?;
            if link.is_some_and(|link| link.space_node == node) {
                runtime
                    .channel_space_link_store
                    .clear(room_jid)
                    .await
                    .map_err(|e| internal_err(format!("channel-space link storage: {e}")))?;
            }
        }
        Ok::<(), AdminErr>(())
    };
    match unlinked.await {
        Ok(()) => SpaceUnlink::Unlinked,
        Err(error) => match deletion_of(&error) {
            SpaceDeletion::Refused => SpaceUnlink::Refused,
            _ => SpaceUnlink::Failed,
        },
    }
}

/// Remove every relation whose object is the Space `node`: its owners,
/// admins, moderators and members. A Space created again under the name
/// starts with none of them. They are in the store of the tenant running the
/// Spaces service `spaces_jid`.
async fn delete_space_relations(
    state: &AppState,
    spaces_jid: &BareJid,
    node: &str,
) -> Result<(), AdminErr> {
    let permissions = state.space_permissions(spaces_jid).map_err(|error| {
        internal_err(format!(
            "no authorization store for deleting Space relations: {error}"
        ))
    })?;
    let object = Object::new(ObjectType::Space, node);
    for relation in ["owner", "admin", "moderator", "member"] {
        let subjects = permissions
            .list_subjects(ListSubjects {
                object: object.clone(),
                relation: Relation::new(relation),
            })
            .await
            .map_err(|error| {
                internal_err(format!(
                    "permission actor failed listing Space relations: {error}"
                ))
            })?;
        for subject in subjects {
            let tuple = Tuple::new(object.clone(), Relation::new(relation), subject);
            match permissions.delete_tuple(DeleteTuple { tuple }).await {
                Ok(())
                | Err(kameo::error::SendError::HandlerError(PermissionError::TupleNotFound)) => {}
                Err(error) => {
                    return Err(internal_err(format!(
                        "permission actor failed deleting a Space relation: {error}"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// The cascade of a Space's deletion, for `spaces:delete` and for a PubSub
/// deletion alike, run under the Space's deletion lock; the caller has
/// refused the Space of an enrolled scope. `space_jid` is the Space's
/// address, where its node name has one; `rooms` says what becomes of the
/// rooms it holds.
async fn cascade_delete(
    state: &AppState,
    service: SpaceService<'_>,
    node_name: &SpaceNode,
    space_jid: Option<&BareJid>,
    rooms: SpaceRooms,
) -> Result<(), AdminErr> {
    // There are two sources of "channels in this space" we need to honor:
    //   1. The persistent channel↔space link projection
    //      (`channel_space_link_store`) — populated by admin V2's
    //      `channels:create`. This is the authoritative source for
    //      admin-managed channels.
    //   2. Legacy/bookmark items stored on the space's pubsub node
    //      (each item's `id` is a managed-room JID).
    // Both are unioned so that every room the Space names is taken out of
    // it. With `SpaceRooms::Destroy`, a room is destroyed only where the
    // Space was its parent: its parent tuple on this node is found and
    // removed here, and neither of the following holds. Its link names
    // another Space. Or only an item whose id is not the room's canonical
    // text (`Room@muc.example.com`, stored as written by earlier releases)
    // names it: such an item folds onto a room that need not belong to this
    // space, though publishing it gave that room a parent tuple on this
    // node and moved its link here. Such a room loses that tuple and link,
    // but is destroyed only when an item under its canonical id is on this
    // node too.
    let node_name = node_name.clone();
    let runtime = service_runtime(state, service)?;

    // Collect the rooms the Space names from both sources.
    let mut targets: BTreeSet<BareJid> = BTreeSet::new();

    let linked = runtime
        .channel_space_link_store
        .list_channels_in_space_node(&node_name)
        .await
        .map_err(|e| internal_err(format!("channel-space link storage: {e}")))?;
    // Links are keyed by room and listed by node name, which every tenant's
    // Spaces may use; only this Spaces service's tenant's rooms are its.
    let space_tenant = state.tenant_key_for_spaces_service(service.spaces_jid);
    for jid in linked {
        if space_tenant.is_some() && state.tenant_key_for_room(&jid) == space_tenant {
            targets.insert(jid);
        }
    }

    let items = service
        .storage
        .get_items(service.spaces_jid, &node_name, None, &[])
        .await
        .map_err(|e| internal_err(format!("pubsub get_items failed: {e}")))?;
    for stored in &items {
        // The Space's avatar and banner items name no room.
        if SpaceImage::from_item_id(&stored.id).is_some() {
            continue;
        }
        if let Ok(room_jid) = stored.id.parse::<BareJid>() {
            targets.insert(room_jid);
        }
    }
    // A room an enrolled host-grant scope manages is never destroyed by a
    // Space's deletion, nor unlinked from it: it ends only when its scope is
    // retired. The whole deletion is refused before anything changes.
    for room_jid in &targets {
        super::refuse_host_grant_room(state, room_jid).await?;
    }
    // A room its tenant's configuration declares is never destroyed with
    // a Space; such a Space's deletion is refused before anything changes.
    // Unlinked, it stands alone.
    // Only a room the Space is the parent of is destroyed with it (see
    // below), so only such a room is refused here.
    if rooms == SpaceRooms::Destroy {
        for room_jid in &targets {
            let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(room_jid) else {
                continue;
            };
            let canonically_named = items.iter().any(|stored| {
                CanonicalBareJid::parse_exact(&stored.id)
                    .is_ok_and(|canonical| canonical.into_bare_jid() == *room_jid)
            });
            let folded_only = !canonically_named
                && items.iter().any(|stored| {
                    CanonicalBareJid::parse_exact(&stored.id).is_err()
                        && stored
                            .id
                            .parse::<BareJid>()
                            .is_ok_and(|jid| jid == *room_jid)
                });
            if folded_only {
                continue;
            }
            if space_is_channel_parent(state, room_jid, &channel_id, &node_name).await? {
                super::refuse_declared_room(state, room_jid)?;
            }
        }
    }
    // A Space being deleted is closed to other servers first: its
    // `federated` setting and the subscriptions remote accounts made to it
    // go in one transaction, and nothing is subscribed to it after; then
    // the service's own subscription records of accounts at other servers
    // go, as when its owner closes it. A deletion that fails later leaves
    // it closed, which is the safe side, and with none of those records.
    crate::server::routes::websocket::s2s_spaces::close_space(
        runtime.db.global(),
        service.spaces_jid,
        &node_name,
    )
    .await
    .map_err(|e| internal_err(format!("closing the Space to other servers failed: {e}")))?;
    if !crate::server::routes::websocket::s2s_spaces::remove_remote_subscription_records(
        service.storage,
        service.spaces_jid,
        &node_name,
        &|address| service.serves(address),
    )
    .await
    {
        return Err(internal_err(
            "removing the subscription records of accounts at other servers failed".to_string(),
        ));
    }
    let bookmarked_rooms: BTreeSet<BareJid> = items
        .iter()
        .filter_map(|stored| stored.id.parse::<BareJid>().ok())
        .collect();
    let canonically_bookmarked_rooms: BTreeSet<BareJid> = items
        .iter()
        .filter_map(|stored| CanonicalBareJid::parse_exact(&stored.id).ok())
        .map(CanonicalBareJid::into_bare_jid)
        .collect();
    let folded_onto_rooms: BTreeSet<BareJid> = items
        .iter()
        .filter(|stored| CanonicalBareJid::parse_exact(&stored.id).is_err())
        .filter_map(|stored| stored.id.parse::<BareJid>().ok())
        .collect();

    let mut cleanups: Vec<SpaceDeleteCleanup> = Vec::new();
    let mut destroy_targets: BTreeSet<BareJid> = BTreeSet::new();
    for room_jid in &targets {
        let mut cleanup = SpaceDeleteCleanup {
            room_jid: room_jid.clone(),
            channel_id: None,
            parent_tuple_deleted: false,
            had_bookmark_item: bookmarked_rooms.contains(room_jid),
            rollback_bookmark_item: None,
            removed_link: None,
        };
        if let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(room_jid) {
            cleanup.channel_id = Some(channel_id.clone());
            match delete_channel_parent_tuple(state, room_jid, &channel_id, &node_name).await {
                Ok(true) => {
                    cleanup.parent_tuple_deleted = true;
                    if !cleanup.had_bookmark_item {
                        cleanup.rollback_bookmark_item =
                            rollback_channel_bookmark_item(state, service, room_jid, &channel_id)
                                .await;
                        if cleanup.rollback_bookmark_item.is_none() {
                            let _ = write_channel_parent_tuple(
                                state,
                                room_jid,
                                &channel_id,
                                &node_name,
                            )
                            .await;
                            rollback_space_delete_cleanups(
                                state,
                                service,
                                &cleanups,
                                &node_name,
                                &BTreeSet::new(),
                                &BTreeSet::new(),
                            )
                            .await;
                            return Err(internal_err(format!(
                                "could not snapshot missing Spaces bookmark for linked channel {room_jid}"
                            )));
                        }
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        room = %room_jid,
                        space_node = %node_name,
                        "cascade destroy: clearing channel parent tuple failed",
                    );
                    rollback_space_delete_cleanups(
                        state,
                        service,
                        &cleanups,
                        &node_name,
                        &BTreeSet::new(),
                        &BTreeSet::new(),
                    )
                    .await;
                    return Err(error);
                }
            }
        }

        let existing_link = match runtime.channel_space_link_store.get(room_jid).await {
            Ok(link) => link,
            Err(error) => {
                cleanups.push(cleanup);
                rollback_space_delete_cleanups(
                    state,
                    service,
                    &cleanups,
                    &node_name,
                    &BTreeSet::new(),
                    &BTreeSet::new(),
                )
                .await;
                return Err(internal_err(format!("channel-space link storage: {error}")));
            }
        };

        if existing_link
            .as_ref()
            .is_some_and(|link| link.space_node != node_name)
        {
            cleanups.push(cleanup);
            continue;
        }

        // Drop the link row only after the parent tuple is gone. If this
        // fails, the link remains so a retry can still find the target.
        match runtime.channel_space_link_store.clear(room_jid).await {
            Ok(true) => {
                cleanup.removed_link = existing_link.or_else(|| {
                    space_jid.map(|space_jid| ChannelSpaceLink {
                        channel_jid: room_jid.clone(),
                        space_jid: space_jid.clone(),
                        space_node: node_name.clone(),
                        created_at: now_unix_seconds(),
                    })
                });
            }
            Ok(false) => {}
            Err(error) => {
                cleanups.push(cleanup);
                rollback_space_delete_cleanups(
                    state,
                    service,
                    &cleanups,
                    &node_name,
                    &BTreeSet::new(),
                    &BTreeSet::new(),
                )
                .await;
                tracing::warn!(
                    error = %error,
                    room = %room_jid,
                    "cascade destroy: clearing channel-space link failed",
                );
                return Err(internal_err(format!(
                    "clearing channel-space link failed for {room_jid}: {error}"
                )));
            }
        }
        if folded_onto_rooms.contains(room_jid) && !canonically_bookmarked_rooms.contains(room_jid)
        {
            // Only items whose ids fold onto this room name it here. Their
            // parent tuple and a link to this node are gone with the space;
            // the room itself is not shown to be this space's.
            cleanups.push(cleanup);
            continue;
        }
        // A room is destroyed only by `spaces:delete`, and only where the
        // Space was its parent: an item or a link alone does not show
        // that, and a room of another MUC service has no parent here.
        if rooms == SpaceRooms::Destroy && cleanup.parent_tuple_deleted {
            destroy_targets.insert(room_jid.clone());
        }
        cleanups.push(cleanup);
    }

    let mut retracted_items: Vec<(String, PubSubItem)> = Vec::new();
    for stored in &items {
        let item_id = stored.id.clone();
        let item = stored.to_pubsub_item();
        if let Err(error) = service
            .storage
            .retract_item(service.spaces_jid, &node_name, &item_id)
            .await
        {
            let failed_restores =
                restore_space_node_items(service, &node_name, &retracted_items, &BTreeSet::new())
                    .await;
            rollback_space_delete_cleanups(
                state,
                service,
                &cleanups,
                &node_name,
                &BTreeSet::new(),
                &failed_restores,
            )
            .await;
            return Err(internal_err(format!(
                "pubsub retract space item failed for {item_id}: {error}"
            )));
        }
        retracted_items.push((item_id, item));
    }

    let mut destroyed_rooms: BTreeSet<BareJid> = BTreeSet::new();
    for room_jid in &destroy_targets {
        // `NotRegistered` is fine (dormant room, no live actor);
        // `DurableWipeFailed` means the registry kept the room because
        // its fenced clustering wipe failed — the cascade must fail
        // and roll back, not record the room as destroyed (#1261).
        if let Err(error) = destroy_space_channel(state, service, room_jid).await {
            let failed_restores =
                restore_space_node_items(service, &node_name, &retracted_items, &destroyed_rooms)
                    .await;
            rollback_space_delete_cleanups(
                state,
                service,
                &cleanups,
                &node_name,
                &destroyed_rooms,
                &failed_restores,
            )
            .await;
            tracing::warn!(
                room = %room_jid,
                "cascade destroy: room registry destroy did not complete",
            );
            return Err(error);
        }
        destroyed_rooms.insert(room_jid.clone());
        forget_extension_bot_room(state, room_jid).await;
    }

    // Nothing below restores the retracted items: the Space's subscribers
    // are told each room left it, as a retract of its bookmark would tell
    // them, while the node still exists to name them.
    for (item_id, _) in &retracted_items {
        state
            .notify_space_retracted(node_name.as_str(), item_id)
            .await;
    }

    // The Space's own relations go while its node still exists, so that a
    // failure here is completed by deleting the Space again.
    delete_space_relations(state, service.spaces_jid, &node_name).await?;

    service
        .storage
        .purge_node(service.spaces_jid, &node_name)
        .await
        .map_err(|e| internal_err(format!("pubsub purge_node failed: {e}")))?;

    let _deleted = service
        .storage
        .delete_node(service.spaces_jid, &node_name)
        .await
        .map_err(|e| internal_err(format!("pubsub delete_node failed: {e}")))?;

    let _existed = runtime
        .spaces_metadata_store
        .delete_by_node(service.spaces_jid, &node_name)
        .await
        .map_err(map_metadata_err)?;

    Ok(())
}

/// Delete catalog membership before destroying the room, so discovery cannot
/// recreate a successfully deleted dormant channel. Failed destruction restores
/// this target; the caller restores its relationships and unprocessed targets.
async fn destroy_space_channel(
    state: &AppState,
    service: SpaceService<'_>,
    room_jid: &BareJid,
) -> Result<(), AdminErr> {
    // Legacy space bookmarks may point at other MUC services. Their localpart
    // must never be used to delete an unrelated channel in our own catalog.
    let channel_id = if room_jid.domain().as_str() == service.muc_domain {
        waddle_xmpp::parse_managed_room_jid(room_jid)
    } else {
        None
    };
    let catalog_tenant = catalog_tenant(state, service)?;
    let runtime = service_runtime(state, service)?;
    let catalog_snapshot = match channel_id.as_deref() {
        Some(channel_id) => get_xmpp_channel(
            runtime.db.global_actor().clone(),
            &catalog_tenant,
            channel_id,
        )
        .await
        .map_err(|error| internal_err(format!("cascade channel catalog lookup failed: {error}")))?,
        None => None,
    };
    if let Some(channel_id) = channel_id.as_deref() {
        delete_xmpp_channel(
            runtime.db.global_actor().clone(),
            &catalog_tenant,
            channel_id,
        )
        .await
        .map_err(|error| internal_err(format!("cascade channel catalog delete failed: {error}")))?;
    }
    let failure = match runtime
            .room_registry
            .ask(waddle_xmpp::muc::room_registry_actor::DestroyRoom {
                room_jid: room_jid.clone(),
                reason: waddle_xmpp::muc::room_registry_actor::DestroyRoomReason::Destroy,
            })
            .await
        {
            Ok(
                waddle_xmpp::muc::room_registry_actor::DestroyRoomOutcome::Destroyed
                | waddle_xmpp::muc::room_registry_actor::DestroyRoomOutcome::NotRegistered,
            ) => None,
            Ok(waddle_xmpp::muc::room_registry_actor::DestroyRoomOutcome::DurableWipeFailed) => {
                Some(format!(
                    "cascade destroy refused for room {room_jid}: durable room-state wipe failed"
                ))
            }
            Ok(waddle_xmpp::muc::room_registry_actor::DestroyRoomOutcome::ReleaseBacklogFull) => {
                Some(format!(
                    "cascade destroy refused for room {room_jid}: exact-release retry backlog is full; retry deletion"
                ))
            }
            Err(error) => Some(format!("cascade destroy failed for room {room_jid}: {error}")),
        };

    if let Some(message) = failure {
        if let Some(snapshot) = catalog_snapshot.as_ref() {
            restore_channel_catalog_record(state, &catalog_tenant, snapshot).await;
        }
        return Err(internal_err(message));
    }
    Ok(())
}

async fn run_members(
    state: &AppState,
    scope: &TenantScope,
    args: &SpacesMembersArgs,
) -> Result<SpacesMembersResult, AdminErr> {
    let (node, _) =
        canonical_space_jid(&scope.spaces_jid, &args.space_jid, args.space_node.as_ref())?;
    super::refuse_host_grant_space(state, &scope.spaces_jid, &node).await?;
    let runtime = scope_runtime(state, scope)?;

    let mut affiliations = runtime
        .pubsub_storage
        .list_node_affiliations(&scope.spaces_jid, &node)
        .await
        .map_err(|e| internal_err(format!("pubsub list_node_affiliations failed: {e}")))?;

    affiliations
        .retain(|(_, aff)| !matches!(aff, PubSubAffiliation::Outcast | PubSubAffiliation::None));
    affiliations.sort_by(|a, b| a.0.cmp(&b.0));

    if let Some(cursor) = args.after_cursor.as_deref() {
        affiliations.retain(|(jid, _)| jid.to_string().as_str() > cursor);
    }

    let limit = args.page_size as usize;
    let total = affiliations.len();
    let entries: Vec<SpaceMemberEntry> = affiliations
        .iter()
        .take(limit)
        .map(|(jid, aff)| SpaceMemberEntry {
            jid: jid.clone(),
            role: SpaceRole::from_pubsub(*aff),
        })
        .collect();
    let next_cursor = if total > limit {
        entries.last().map(|entry| entry.jid.to_string())
    } else {
        None
    };
    Ok(SpacesMembersResult {
        entries,
        next_cursor,
    })
}

async fn run_set_role(
    state: &AppState,
    scope: &TenantScope,
    args: &SpacesSetRoleArgs,
    account_domain: &str,
) -> Result<SpacesSetRoleResult, AdminErr> {
    let (node, _) =
        canonical_space_jid(&scope.spaces_jid, &args.space_jid, args.space_node.as_ref())?;
    super::refuse_host_grant_space(state, &scope.spaces_jid, &node).await?;
    // ADR-0020 D8 at issuance: the owner and admin roles are the node's
    // Owner and Publisher affiliations, which administer the Space and
    // place rooms in it. They are written only for an account of this
    // deployment or of a trusted home of the S2S snapshot the replica
    // runs; a standing written for any other home would not be honoured at
    // the effect either. The member role and a removal are written for any
    // account.
    if matches!(args.role, SpaceRole::Owner | SpaceRole::Admin) {
        let admitted = crate::spaces_pubsub_seed::replica_seed_issuance(state, account_domain)
            .is_some_and(|issuance| issuance.admits_privileged_subject(&args.member_jid));
        if !admitted {
            return Err(Box::new(CommandResult::Error(XmppError::not_allowed(
                Some(
                    "owner and admin roles are granted to accounts of this deployment and of its \
                 trusted servers only"
                        .to_string(),
                ),
            ))));
        }
    }
    let runtime = scope_runtime(state, scope)?;
    let exists = runtime
        .pubsub_storage
        .get_node(&scope.spaces_jid, &node)
        .await
        .map_err(|e| internal_err(format!("pubsub get_node failed: {e}")))?
        .is_some();
    if !exists {
        return Err(Box::new(CommandResult::Error(XmppError::item_not_found(
            Some(format!("no space '{}'", args.space_jid)),
        ))));
    }
    let target_aff = args.role.to_pubsub();
    runtime
        .pubsub_storage
        .set_affiliation(&scope.spaces_jid, &node, &args.member_jid, target_aff)
        .await
        .map_err(|e| internal_err(format!("pubsub set_affiliation failed: {e}")))?;

    Ok(SpacesSetRoleResult {
        member_jid: args.member_jid.clone(),
        role: args.role,
    })
}

// ---------------------------------------------------------------------------
// Response builders (typed struct → XEP-0004 result form)
// ---------------------------------------------------------------------------

pub fn build_list_form(result: &SpacesListResult) -> DataForm {
    let mut form = DataForm::new(FormType::Result)
        .add_reported(Field::new("space_jid", FieldType::JidSingle).with_label("Space JID"))
        .add_reported(Field::new("space_node", FieldType::TextSingle).with_label("Space Node"))
        .add_reported(Field::new("name", FieldType::TextSingle).with_label("Name"))
        .add_reported(Field::new("description", FieldType::TextSingle).with_label("Description"))
        .add_reported(Field::new("icon_url", FieldType::TextSingle).with_label("Icon URL"))
        .add_reported(Field::new("channel_count", FieldType::TextSingle).with_label("Channels"))
        .add_reported(Field::new("member_count", FieldType::TextSingle).with_label("Members"))
        .add_reported(Field::new("federated", FieldType::Boolean).with_label("Federated"));
    for entry in &result.entries {
        let row = vec![
            Field::new("space_jid", FieldType::JidSingle).with_value(entry.space_jid.to_string()),
            Field::new("space_node", FieldType::TextSingle)
                .with_value(entry.space_node.to_string()),
            Field::new("name", FieldType::TextSingle).with_value(entry.name.clone()),
            Field::new("description", FieldType::TextSingle)
                .with_value(entry.description.clone().unwrap_or_default()),
            Field::new("icon_url", FieldType::TextSingle)
                .with_value(entry.icon_url.clone().unwrap_or_default()),
            Field::new("channel_count", FieldType::TextSingle)
                .with_value(entry.channel_count.to_string()),
            Field::new("member_count", FieldType::TextSingle)
                .with_value(entry.member_count.to_string()),
            Field::boolean("federated", entry.federated),
        ];
        form = form.add_item(row);
    }
    form
}

pub fn build_space_form(form_type: &str, space: &SpaceRef) -> DataForm {
    let mut form = DataForm::new(FormType::Result)
        .add_field(Field::form_type(form_type))
        .add_field(
            Field::new("space_jid", FieldType::JidSingle).with_value(space.space_jid.to_string()),
        )
        .add_field(Field::text_single(
            "space_node",
            space.space_node.to_string(),
        ))
        .add_field(Field::text_single("name", space.name.clone()))
        .add_field(Field::text_single(
            "federated",
            if space.federated { "1" } else { "0" },
        ));
    if let Some(description) = space.description.as_ref() {
        form = form.add_field(Field::text_single("description", description));
    }
    if let Some(icon_url) = space.icon_url.as_ref() {
        form = form.add_field(Field::text_single("icon_url", icon_url));
    }
    form
}

pub fn build_members_form(result: &SpacesMembersResult) -> DataForm {
    let mut form = DataForm::new(FormType::Result)
        .add_reported(Field::new("jid", FieldType::JidSingle).with_label("JID"))
        .add_reported(Field::new("role", FieldType::TextSingle).with_label("Role"));
    for entry in &result.entries {
        let row = vec![
            Field::new("jid", FieldType::JidSingle).with_value(entry.jid.to_string()),
            Field::new("role", FieldType::TextSingle).with_value(entry.role.as_wire().to_string()),
        ];
        form = form.add_item(row);
    }
    form
}

pub fn build_set_role_form(result: &SpacesSetRoleResult) -> DataForm {
    DataForm::new(FormType::Result)
        .add_field(Field::form_type(NODE_SET_ROLE))
        .add_field(
            Field::new("member_jid", FieldType::JidSingle)
                .with_value(result.member_jid.to_string()),
        )
        .add_field(Field::text_single("role", result.role.as_wire()))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn submit_form(extra: Vec<Field>) -> DataForm {
        let mut form = DataForm::new(FormType::Submit).add_field(Field::form_type(NODE_LIST));
        for field in extra {
            form = form.add_field(field);
        }
        form
    }

    #[test]
    fn role_wire_round_trips() {
        for role in [
            SpaceRole::Owner,
            SpaceRole::Admin,
            SpaceRole::Member,
            SpaceRole::None,
        ] {
            let wire = role.as_wire();
            assert_eq!(SpaceRole::parse(wire), Ok(role));
        }
    }

    #[test]
    fn role_parse_rejects_garbage() {
        assert!(SpaceRole::parse("outcast").is_err());
        assert!(SpaceRole::parse("OWNER").is_err());
        assert!(SpaceRole::parse("").is_err());
    }

    #[test]
    fn role_pubsub_mapping_is_lossy_for_outcast() {
        assert_eq!(
            SpaceRole::from_pubsub(PubSubAffiliation::Outcast),
            SpaceRole::None
        );
        assert_eq!(
            SpaceRole::from_pubsub(PubSubAffiliation::Owner),
            SpaceRole::Owner
        );
        assert_eq!(
            SpaceRole::from_pubsub(PubSubAffiliation::Publisher),
            SpaceRole::Admin
        );
        assert_eq!(
            SpaceRole::from_pubsub(PubSubAffiliation::Member),
            SpaceRole::Member
        );
    }

    #[test]
    fn parse_list_args_returns_defaults_on_missing_form() {
        let args = parse_list_args(None).expect("ok");
        assert_eq!(args.prefix, None);
        assert_eq!(args.page_size, DEFAULT_PAGE_SIZE);
    }

    #[test]
    fn parse_list_args_clamps_page_size() {
        let form = submit_form(vec![Field::text_single("page_size", "10000")]);
        let args = parse_list_args(Some(&form)).expect("ok");
        assert_eq!(args.page_size, MAX_PAGE_SIZE);
    }

    #[test]
    fn parse_create_args_requires_name() {
        let form = DataForm::new(FormType::Submit).add_field(Field::form_type(NODE_CREATE));
        let err = parse_create_args(Some(&form)).expect_err("missing name");
        assert!(err.contains("name"));
    }

    #[test]
    fn parse_create_args_rejects_overlong_name() {
        let long = "x".repeat(MAX_NAME_LEN + 1);
        let form = DataForm::new(FormType::Submit)
            .add_field(Field::form_type(NODE_CREATE))
            .add_field(Field::text_single("name", &long));
        let err = parse_create_args(Some(&form)).expect_err("overlong");
        assert!(err.contains("80"));
    }

    #[test]
    fn parse_create_args_accepts_name_only() {
        let form = DataForm::new(FormType::Submit)
            .add_field(Field::form_type(NODE_CREATE))
            .add_field(Field::text_single("name", "Engineering"));
        let args = parse_create_args(Some(&form)).expect("ok");
        assert_eq!(args.name, "Engineering");
        assert_eq!(args.description, None);
        assert_eq!(args.icon_url, None);
    }

    #[test]
    fn parse_delete_args_requires_confirm_yes() {
        let form = DataForm::new(FormType::Submit)
            .add_field(Field::form_type(NODE_DELETE))
            .add_field(Field::text_single("space_jid", "eng@spaces.localhost"))
            .add_field(Field::text_single("confirm", "no"));
        let err = parse_delete_args(Some(&form)).expect_err("confirm=no rejected");
        assert!(err.contains("confirm"));
    }

    #[test]
    fn create_and_update_args_read_the_optional_federated_field() {
        let create = DataForm::new(FormType::Submit)
            .add_field(Field::form_type(NODE_CREATE))
            .add_field(Field::text_single("name", "Engineering"))
            .add_field(Field::text_single("federated", "1"));
        assert_eq!(
            parse_create_args(Some(&create)).expect("create").federated,
            Some(true)
        );
        let update = DataForm::new(FormType::Submit)
            .add_field(Field::form_type(NODE_UPDATE))
            .add_field(Field::text_single("space_jid", "eng@spaces.localhost"));
        assert_eq!(
            parse_update_args(Some(&update)).expect("update").federated,
            None
        );
        let update = update.add_field(Field::text_single("federated", "0"));
        assert_eq!(
            parse_update_args(Some(&update)).expect("update").federated,
            Some(false)
        );
    }

    #[test]
    fn parse_set_role_args_validates_role() {
        let form = DataForm::new(FormType::Submit)
            .add_field(Field::form_type(NODE_SET_ROLE))
            .add_field(Field::text_single("space_jid", "eng@spaces.localhost"))
            .add_field(Field::text_single("member_jid", "alice@localhost"))
            .add_field(Field::text_single("role", "ceo"));
        let err = parse_set_role_args(Some(&form)).expect_err("ceo rejected");
        assert!(err.contains("role"));
    }

    #[test]
    fn build_list_form_emits_columns_and_cursor() {
        let result = SpacesListResult {
            entries: vec![SpaceListEntry {
                space_jid: "eng@spaces.localhost".parse().expect("jid"),
                space_node: SpaceNode::from("eng"),
                name: "Engineering".to_string(),
                description: Some("Hack".to_string()),
                icon_url: None,
                channel_count: 3,
                member_count: 5,
                federated: false,
            }],
            next_cursor: Some("eng".to_string()),
        };
        let form = build_list_form(&result);
        assert!(matches!(form.form_type, FormType::Result));
        assert_eq!(form.reported.len(), 8);
        assert_eq!(form.items.len(), 1);
        assert!(
            form.fields.is_empty(),
            "multi-item result carries no top-level fields"
        );
    }

    #[test]
    fn space_jid_projection_round_trips_xep0106_escaped_node_ids() {
        let spaces_jid: BareJid = "spaces.localhost".parse().expect("spaces jid");
        let node = SpaceNode::from("music/a");
        let projected = space_jid_for_node(&spaces_jid, &node).expect("projected jid");
        assert_eq!(projected.to_string(), "music\\2fa@spaces.localhost");
        assert_eq!(
            crate::space_identity::space_node_name(&projected).as_deref(),
            Some("music/a")
        );
    }

    #[test]
    fn build_space_form_uses_supplied_command_form_type() {
        let space = SpaceRef {
            space_jid: "eng@spaces.localhost".parse().expect("jid"),
            space_node: SpaceNode::from("eng"),
            name: "Engineering".to_string(),
            description: None,
            icon_url: None,
            federated: true,
        };
        let form = build_space_form(NODE_UPDATE, &space);
        assert_eq!(form.value("federated"), Some("1"));
        assert!(matches!(form.form_type, FormType::Result));
        assert_eq!(form.value("FORM_TYPE"), Some(NODE_UPDATE));
    }

    #[test]
    fn channel_type_from_room_config_preserves_announcement() {
        let config = waddle_xmpp::muc::RoomConfig {
            moderated: true,
            ..waddle_xmpp::muc::RoomConfig::default()
        };

        assert_eq!(
            super::channel_type_from_room_config(&config),
            "announcement"
        );
    }

    #[test]
    fn catalog_channel_type_takes_precedence_over_room_config() {
        let config = waddle_xmpp::muc::RoomConfig {
            moderated: false,
            ..waddle_xmpp::muc::RoomConfig::default()
        };

        assert_eq!(
            super::channel_type_from_catalog_or_room_config(Some("announcement"), &config),
            "announcement"
        );
    }

    #[test]
    fn mint_localpart_slugifies_uppercase_and_spaces() {
        let lp = mint_space_localpart("Hello World!");
        assert!(lp.starts_with("hello-world-"), "got: {lp}");
    }

    #[test]
    fn mint_localpart_falls_back_to_space_for_garbage_name() {
        let lp = mint_space_localpart("???");
        assert!(lp.starts_with("space-"), "got: {lp}");
    }
}

#[cfg(test)]
#[path = "space_catalog_cascade_tests.rs"]
mod space_catalog_cascade_tests;

#[cfg(test)]
#[path = "spaces_tenant_tests.rs"]
mod spaces_tenant_tests;
