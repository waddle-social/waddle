//! Two tenants' Spaces services each hold a Space of the same node name. The
//! Space administration commands act on the Spaces service of the caller's
//! own tenant and never touch the other tenant's Space.

use super::{
    caller_or_forbidden, run_delete, run_list, run_update, AppState, Arc, BareJid, CommandContext,
    CommandResult, SpaceMetadata, SpaceNode, SpacesDeleteArgs, SpacesListArgs, SpacesUpdateArgs,
};

use crate::server::tenant_scope::TenantScope;
use crate::server::topology::tenant_tests::{multi_tenant_state, seed_every_tenant};
use crate::spaces_metadata::space_service_jid;
use waddle_xmpp::xep::xep0050::Command;

const DEFAULT_OWNER: &str = "owner@localhost";
const TENANT_OWNER: &str = "rawkode@rawkode.chat";
const NODE: &str = "projects";

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("JID")
}

async fn two_tenants() -> Arc<AppState> {
    let manifest = serde_json::from_value(serde_json::json!({
        "tenantId": "rawkode.chat",
        "admins": ["rawkode@rawkode.chat"],
    }))
    .expect("manifest");
    let state = multi_tenant_state(&[manifest], vec![jid(DEFAULT_OWNER)]).await;
    seed_every_tenant(&state).await;
    state
}

fn scopes(state: &AppState) -> (TenantScope, TenantScope) {
    let default = state.default_tenant_scope();
    let tenant = state
        .tenant_scope_for_account(&jid(TENANT_OWNER))
        .expect("tenant scope");
    assert_ne!(default.spaces_jid, tenant.spaces_jid);
    (default, tenant)
}

fn context(caller: &str) -> CommandContext {
    CommandContext {
        from: format!("{caller}/admin").parse().expect("caller"),
        authenticated_user_id: Some(caller.to_string()),
        iq: xmpp_parsers::iq::Iq::from_get("admin", xmpp_parsers::ping::Ping),
        command: Command::new("spaces:list"),
        tenant_id: None,
        placement_generation: None,
        cancel_rx: None,
        chunk_tx: None,
    }
}

/// A Space of node `projects` on `scope`'s Spaces service, named `name`.
async fn seed_projects(state: &AppState, scope: &TenantScope, name: &str) {
    state
        .pubsub_storage
        .get_or_create_node(&scope.spaces_jid, NODE)
        .await
        .expect("space node");
    let space_jid = BareJid::from_parts(Some(&jid_node(NODE)), scope.spaces_jid.domain());
    state
        .spaces_metadata_store
        .upsert(&SpaceMetadata {
            space_jid,
            space_node: SpaceNode::from(NODE),
            name: name.to_owned(),
            description: None,
            icon_url: None,
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
        })
        .await
        .expect("space metadata");
}

fn jid_node(node: &str) -> jid::NodePart {
    jid::NodePart::new(node).expect("node part").into_owned()
}

async fn name_on(state: &AppState, scope: &TenantScope) -> Option<String> {
    state
        .spaces_metadata_store
        .get_by_node(&scope.spaces_jid, &SpaceNode::from(NODE))
        .await
        .expect("metadata lookup")
        .map(|row| row.name)
}

fn space_jid_on(scope: &TenantScope) -> BareJid {
    BareJid::from_parts(Some(&jid_node(NODE)), scope.spaces_jid.domain())
}

async fn listed_names(state: &AppState, scope: &TenantScope) -> Vec<String> {
    let args = SpacesListArgs {
        prefix: None,
        page_size: 50,
        after_cursor: None,
    };
    run_list(state, scope, &args)
        .await
        .unwrap_or_else(|_| panic!("spaces:list"))
        .entries
        .into_iter()
        .map(|entry| entry.name)
        .collect()
}

#[tokio::test]
async fn each_tenants_owner_administers_its_own_spaces_service() {
    let state = two_tenants().await;
    let (default, tenant) = scopes(&state);

    let (caller, scope) = caller_or_forbidden(&context(TENANT_OWNER), &state)
        .await
        .unwrap_or_else(|_| panic!("a tenant owner administers its tenant's Spaces"));
    assert_eq!(caller, jid(TENANT_OWNER));
    assert_eq!(scope.spaces_jid, tenant.spaces_jid);

    let (_, scope) = caller_or_forbidden(&context(DEFAULT_OWNER), &state)
        .await
        .unwrap_or_else(|_| panic!("the default tenant's owner administers its Spaces"));
    assert_eq!(scope.spaces_jid, default.spaces_jid);

    // An account that owns no tenant is refused.
    let refused = caller_or_forbidden(&context("stranger@rawkode.chat"), &state).await;
    assert!(
        matches!(*refused.expect_err("not an owner"), CommandResult::Error(_)),
        "a tenant account that is no owner is refused"
    );
}

#[tokio::test]
async fn the_same_node_on_two_spaces_services_is_two_spaces() {
    let state = two_tenants().await;
    let (default, tenant) = scopes(&state);
    seed_projects(&state, &default, "Default Projects").await;
    seed_projects(&state, &tenant, "Tenant Projects").await;

    assert_eq!(
        name_on(&state, &default).await.as_deref(),
        Some("Default Projects")
    );
    assert_eq!(
        name_on(&state, &tenant).await.as_deref(),
        Some("Tenant Projects")
    );
    assert!(listed_names(&state, &default)
        .await
        .contains(&"Default Projects".to_owned()));
    let tenant_names = listed_names(&state, &tenant).await;
    assert!(tenant_names.contains(&"Tenant Projects".to_owned()));
    assert!(!tenant_names.contains(&"Default Projects".to_owned()));

    // An update through one tenant leaves the other tenant's Space alone.
    run_update(
        &state,
        &tenant,
        &SpacesUpdateArgs {
            space_jid: space_jid_on(&tenant),
            space_node: None,
            name: Some("Renamed".to_owned()),
            description: None,
            icon_url: None,
        },
    )
    .await
    .unwrap_or_else(|_| panic!("spaces:update"));
    assert_eq!(name_on(&state, &tenant).await.as_deref(), Some("Renamed"));
    assert_eq!(
        name_on(&state, &default).await.as_deref(),
        Some("Default Projects")
    );

    // A deletion through one tenant leaves the other tenant's metadata alone.
    run_delete(
        &state,
        &tenant,
        &SpacesDeleteArgs {
            space_jid: space_jid_on(&tenant),
            space_node: None,
            confirm: "yes".to_owned(),
        },
        "rawkode.chat",
    )
    .await
    .unwrap_or_else(|error| match *error {
        CommandResult::Error(error) => panic!("spaces:delete: {error:?}"),
        _ => panic!("spaces:delete did not complete"),
    });
    assert_eq!(name_on(&state, &tenant).await, None);
    assert_eq!(
        name_on(&state, &default).await.as_deref(),
        Some("Default Projects")
    );
    assert_eq!(
        space_service_jid(&space_jid_on(&default)),
        default.spaces_jid,
        "a Space's service is the Spaces service of its address"
    );
}

/// A tenant with its own database-backed services is administered in its own
/// database: its Spaces are created, listed, updated and deleted there and
/// the deployment's shared stores never see them.
#[tokio::test]
async fn a_tenant_with_its_own_services_is_administered_in_its_own_database() {
    use super::{run_create, SpacesCreateArgs};
    use crate::server::tenant_services::TenantServicesFactory;

    let dir = tempfile::tempdir().expect("tempdir");
    let state = two_tenants().await;
    let (_, tenant) = scopes(&state);
    let factory = TenantServicesFactory::new(dir.path());
    state
        .open_tenant_services(&factory, tenant.tenant.tenant_id())
        .await
        .expect("open the tenant's services");
    let runtime = state
        .tenant_runtime_for_scope(&tenant)
        .expect("tenant runtime");
    assert!(runtime.has_own_services());

    let created = run_create(
        &state,
        &tenant,
        &SpacesCreateArgs {
            name: "Own".to_owned(),
            description: None,
            icon_url: None,
        },
        "rawkode.chat",
    )
    .await
    .unwrap_or_else(|_| panic!("spaces:create"));
    let node = created.space_node.to_string();

    // The Space is in the tenant's own storage, not the deployment's.
    assert!(runtime
        .pubsub_storage
        .get_node(&tenant.spaces_jid, &node)
        .await
        .expect("own pubsub")
        .is_some());
    assert!(state
        .pubsub_storage
        .get_node(&tenant.spaces_jid, &node)
        .await
        .expect("shared pubsub")
        .is_none());
    assert!(runtime
        .spaces_metadata_store
        .get_by_node(&tenant.spaces_jid, &created.space_node)
        .await
        .expect("own metadata")
        .is_some());
    assert!(state
        .spaces_metadata_store
        .get_by_node(&tenant.spaces_jid, &created.space_node)
        .await
        .expect("shared metadata")
        .is_none());
    assert!(listed_names(&state, &tenant)
        .await
        .contains(&"Own".to_owned()));

    run_update(
        &state,
        &tenant,
        &SpacesUpdateArgs {
            space_jid: created.space_jid.clone(),
            space_node: None,
            name: Some("Renamed".to_owned()),
            description: None,
            icon_url: None,
        },
    )
    .await
    .unwrap_or_else(|_| panic!("spaces:update"));
    assert_eq!(
        runtime
            .spaces_metadata_store
            .get_by_node(&tenant.spaces_jid, &created.space_node)
            .await
            .expect("own metadata")
            .map(|row| row.name)
            .as_deref(),
        Some("Renamed")
    );

    run_delete(
        &state,
        &tenant,
        &SpacesDeleteArgs {
            space_jid: created.space_jid.clone(),
            space_node: None,
            confirm: "yes".to_owned(),
        },
        "rawkode.chat",
    )
    .await
    .unwrap_or_else(|error| match *error {
        CommandResult::Error(error) => panic!("spaces:delete: {error:?}"),
        _ => panic!("spaces:delete did not complete"),
    });
    assert!(runtime
        .pubsub_storage
        .get_node(&tenant.spaces_jid, &node)
        .await
        .expect("own pubsub")
        .is_none());
    assert!(!listed_names(&state, &tenant)
        .await
        .contains(&"Renamed".to_owned()));
}

/// A tenant's Space that names a room of another tenant's MUC service does
/// not change that room's relations when it is deleted: the other tenant's
/// channel keeps its parent grant on its own Space of the same node.
#[tokio::test]
async fn deleting_a_space_leaves_another_tenants_room_it_names_alone() {
    let state = two_tenants().await;
    let (default, tenant) = scopes(&state);
    assert_ne!(default.muc_domain, tenant.muc_domain);
    seed_projects(&state, &default, "Default Projects").await;
    seed_projects(&state, &tenant, "Tenant Projects").await;
    let general =
        waddle_xmpp::managed_room_jid("general", default.muc_domain.as_str()).expect("room JID");
    super::write_channel_parent_tuple(&state, &general, "general", NODE)
        .await
        .unwrap_or_else(|_| panic!("the default tenant's Space is general's parent"));
    let item = waddle_xmpp::xep::build_channel_item(
        &waddle_xmpp::ChannelInfo {
            id: "general".to_owned(),
            name: "general".to_owned(),
            channel_type: "text".to_owned(),
        },
        default.muc_domain.as_str(),
    )
    .expect("bookmark");
    state
        .pubsub_storage
        .publish_item(&tenant.spaces_jid, NODE, &item, None, false)
        .await
        .expect("the tenant's Space names the default tenant's room");

    run_delete(
        &state,
        &tenant,
        &SpacesDeleteArgs {
            space_jid: space_jid_on(&tenant),
            space_node: None,
            confirm: "yes".to_owned(),
        },
        "rawkode.chat",
    )
    .await
    .unwrap_or_else(|error| match *error {
        CommandResult::Error(error) => panic!("spaces:delete: {error:?}"),
        _ => panic!("spaces:delete did not complete"),
    });

    assert!(
        super::space_is_channel_parent(&state, &general, "general", NODE)
            .await
            .unwrap_or_else(|_| panic!("parent lookup"))
    );
    assert_eq!(name_on(&state, &tenant).await, None);
}
