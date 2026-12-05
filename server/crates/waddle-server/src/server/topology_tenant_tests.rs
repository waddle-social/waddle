//! Each tenant is seeded with its own baseline rooms, General Space
//! bookmarks and administrators, at startup and when a tenants-directory reload
//! activates it.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use jid::BareJid;
use tokio_util::sync::CancellationToken;
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::identity::CanonicalDomain;
use waddle_xmpp::muc::room_registry_actor::GetRoom;
use waddle_xmpp::pubsub::Affiliation;

use super::{
    bootstrap_fresh_xmpp_topology, provision_new_tenants, start_tenant_provisioning, AppState,
    ProvisionedTenant, ProvisionedTenants, XmppServiceDomains,
};
use crate::db::{DatabaseConfig, DatabasePool};
use crate::server::tenancy_bootstrap::{load_tenant_manifests_with_digest, TenantManifestSpec};
use crate::server::tenant_admins::TenantAdmins;
use crate::server::tenant_routing::{reconcile_tenants_dir_once, TenantHostResolver};
use crate::server::tenant_scope::TenantKey;
use crate::server::xmpp_channels::{get_xmpp_channel, list_xmpp_channels};

const SEEDED: [&str; 3] = ["chat", "announcements", "github-actions"];

fn tenant(id: &str) -> TenantId {
    TenantId::parse(id).expect("tenant id")
}

/// The key of the active tenant whose accounts live at `domain`.
fn key(state: &AppState, domain: &str) -> TenantKey {
    let tenant = state
        .tenant_resolver
        .tenant_for_account_domain(domain)
        .expect("active tenant");
    state.tenant_resolver.tenant_key(&tenant)
}

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("JID")
}

/// The manifest JSON of `tenant_id`, whose administrators are `admins`
/// (localparts, at the tenant's own domain).
fn manifest_json(tenant_id: &str, admins: &[&str]) -> serde_json::Value {
    let admins: Vec<String> = admins
        .iter()
        .map(|localpart| format!("{localpart}@{tenant_id}"))
        .collect();
    serde_json::json!({ "tenantId": tenant_id, "admins": admins })
}

fn manifest(tenant_id: &str, admins: &[&str]) -> TenantManifestSpec {
    serde_json::from_value(manifest_json(tenant_id, admins)).expect("manifest")
}

/// A deployment whose default tenant is `localhost` (`muc.localhost`,
/// `spaces.localhost`), serving the tenants `manifests` declare.
pub(crate) async fn multi_tenant_state(
    manifests: &[TenantManifestSpec],
    default_admins: Vec<BareJid>,
) -> Arc<AppState> {
    let db_pool = DatabasePool::try_new(DatabaseConfig::default())
        .await
        .expect("db pool");
    let mut state = AppState::new(Arc::new(db_pool));
    // The default tenant of a deployment whose manifests do not name it
    // (`localhost`) is administered by `WADDLE_SERVER_ADMINS`.
    let mut fallback = state.tenant_resolver.fallback_tenant();
    let default_admins: Vec<&str> = default_admins.iter().map(|jid| jid.as_str()).collect();
    fallback.admins =
        TenantAdmins::parse(&fallback.xmpp_domain, &default_admins).expect("default tenant admins");
    let resolver = TenantHostResolver::multi_tenant(fallback, manifests).expect("tenant resolver");
    state.tenant_resolver = Arc::new(resolver);
    state.reconcile_tenant_runtimes();
    Arc::new(state)
}

/// Seed the default tenant as startup does, then every other tenant.
pub(crate) async fn seed_every_tenant(state: &Arc<AppState>) -> ProvisionedTenants {
    let services = XmppServiceDomains::new(
        "localhost",
        state.muc_domain.as_str(),
        state.spaces_jid.as_str(),
    );
    let account_domain = CanonicalDomain::parse_exact("localhost").expect("account domain");
    bootstrap_fresh_xmpp_topology(
        state,
        Arc::clone(&state.pubsub_storage),
        &services,
        &account_domain,
        &state.room_registry,
    )
    .await
    .expect("default tenant topology");
    let mut provisioned = ProvisionedTenants::new();
    provision_new_tenants(
        state,
        &state.pubsub_storage,
        &state.room_registry,
        &mut provisioned,
    )
    .await;
    provisioned
}

async fn catalog_ids(state: &AppState, catalog: &TenantKey) -> Vec<String> {
    list_xmpp_channels(state.db_pool.global_actor().clone(), catalog, 100, 0)
        .await
        .expect("catalog")
        .into_iter()
        .map(|channel| channel.id)
        .collect()
}

async fn general_bookmarks(state: &AppState, spaces_jid: &BareJid) -> Vec<String> {
    state
        .pubsub_storage
        .get_items(spaces_jid, "general", None, &[])
        .await
        .expect("General Space items")
        .into_iter()
        .map(|item| item.id)
        .collect()
}

#[tokio::test]
async fn each_tenant_is_seeded_with_its_own_rooms_bookmarks_and_owners() {
    let state = multi_tenant_state(
        &[manifest("rawkode.chat", &["rawkode"])],
        vec![jid("owner@localhost")],
    )
    .await;
    let provisioned = seed_every_tenant(&state).await;
    assert_eq!(
        provisioned,
        ProvisionedTenants::from([(
            tenant("rawkode.chat"),
            ProvisionedTenant {
                admins: TenantAdmins::parse(
                    &"rawkode.chat".parse().expect("domain"),
                    &["rawkode@rawkode.chat"]
                )
                .expect("admins"),
                rooms: crate::server::declared_rooms::DeclaredRooms::builtin(),
            }
        )])
    );

    let other = key(&state, "rawkode.chat");
    assert_eq!(other.as_str(), "rawkode.chat");
    assert_eq!(other.tenant_id(), &tenant("rawkode.chat"));
    assert_eq!(
        catalog_ids(&state, &state.default_tenant_key()).await,
        SEEDED
    );
    assert_eq!(catalog_ids(&state, &other).await, SEEDED);

    // Each tenant's rooms are at its own MUC service.
    for room in ["chat@muc.localhost", "chat@muc.rawkode.chat"] {
        let actor = state
            .room_registry
            .ask(GetRoom {
                room_jid: jid(room),
            })
            .await
            .expect("room registry");
        assert!(actor.is_some(), "{room} has a room actor");
    }

    // Each General Space bookmarks its own tenant's rooms only.
    let tenant_spaces = jid("spaces.rawkode.chat");
    let tenant_bookmarks = general_bookmarks(&state, &tenant_spaces).await;
    assert!(tenant_bookmarks.contains(&"chat@muc.rawkode.chat".to_string()));
    assert!(tenant_bookmarks
        .iter()
        .all(|item| item.ends_with("@muc.rawkode.chat")));
    let default_bookmarks = general_bookmarks(&state, &state.spaces_jid).await;
    assert!(default_bookmarks.contains(&"chat@muc.localhost".to_string()));
    assert!(default_bookmarks
        .iter()
        .all(|item| item.ends_with("@muc.localhost")));

    // A manifest owner owns its tenant's Spaces, and only those; the
    // default tenant's owners own nothing of the other tenant.
    let tenant_owner = jid("rawkode@rawkode.chat");
    let owns = |rows: Vec<(String, Affiliation)>| {
        rows.into_iter()
            .any(|(_, affiliation)| matches!(affiliation, Affiliation::Owner))
    };
    assert!(owns(
        state
            .pubsub_storage
            .list_entity_affiliations(&tenant_spaces, &tenant_owner)
            .await
            .expect("tenant owner affiliations")
    ));
    assert!(!owns(
        state
            .pubsub_storage
            .list_entity_affiliations(&state.spaces_jid, &tenant_owner)
            .await
            .expect("tenant owner affiliations at the default tenant")
    ));
    assert!(!owns(
        state
            .pubsub_storage
            .list_entity_affiliations(&tenant_spaces, &jid("owner@localhost"))
            .await
            .expect("default owner affiliations at the tenant")
    ));

    // Seeding again changes nothing.
    let again = seed_every_tenant(&state).await;
    assert_eq!(again, provisioned);
    assert_eq!(
        catalog_ids(&state, &state.default_tenant_key()).await,
        SEEDED
    );
    assert_eq!(catalog_ids(&state, &other).await, SEEDED);
    assert_eq!(
        general_bookmarks(&state, &tenant_spaces).await.len(),
        tenant_bookmarks.len()
    );
}

#[tokio::test]
async fn a_single_tenant_deployment_seeds_only_the_default_tenant() {
    let db_pool = DatabasePool::try_new(DatabaseConfig::default())
        .await
        .expect("db pool");
    let state = Arc::new(AppState::new(Arc::new(db_pool)));
    let provisioned = seed_every_tenant(&state).await;
    assert!(provisioned.is_empty());
    assert_eq!(
        catalog_ids(&state, &state.default_tenant_key()).await,
        SEEDED
    );
}

async fn write_manifest(dir: &Path, tenant_id: &str, admins: &[&str]) {
    tokio::fs::write(
        dir.join(format!("{tenant_id}.json")),
        manifest_json(tenant_id, admins).to_string(),
    )
    .await
    .expect("write manifest");
}

#[tokio::test]
async fn a_tenant_added_by_a_tenants_directory_reload_is_provisioned() {
    let dir = tempfile::tempdir().expect("tenants directory");
    write_manifest(dir.path(), "example.waddle.social", &["alice"]).await;
    let (digest, manifests) = load_tenant_manifests_with_digest(dir.path())
        .await
        .expect("manifests")
        .expect("tenants directory exists");
    let state = multi_tenant_state(&manifests, Vec::new()).await;
    let stop = CancellationToken::new();
    start_tenant_provisioning(
        Arc::clone(&state),
        Arc::clone(&state.pubsub_storage),
        state.room_registry.clone(),
        stop.clone(),
    )
    .await;
    let example = key(&state, "example.waddle.social");
    assert_eq!(catalog_ids(&state, &example).await, SEEDED);
    assert!(state
        .tenant_resolver
        .tenant_for_account_domain("rawkode.chat")
        .is_none());

    write_manifest(dir.path(), "rawkode.chat", &["rawkode"]).await;
    let mut last_digest = Some(digest);
    reconcile_tenants_dir_once(
        dir.path(),
        &mut last_digest,
        &state.tenant_resolver,
        None,
        None,
    )
    .await
    .expect("reload");
    let added = key(&state, "rawkode.chat");

    let seeded = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if get_xmpp_channel(state.db_pool.global_actor().clone(), &added, "chat")
                .await
                .expect("catalog")
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    stop.cancel();
    assert!(seeded.is_ok(), "the reloaded tenant is provisioned");
    assert_eq!(catalog_ids(&state, &added).await, SEEDED);
    assert!(general_bookmarks(&state, &jid("spaces.rawkode.chat"))
        .await
        .contains(&"chat@muc.rawkode.chat".to_string()));
}

async fn is_deployment_owner(state: &AppState, tenant_id: &TenantId, account: &str) -> bool {
    use crate::permissions::{CheckPermission, ForTenant, Object, ObjectType, Permission, Subject};
    state
        .permission_actor
        .ask(ForTenant::new(
            tenant_id.clone(),
            CheckPermission {
                subject: Subject::user(account),
                permission: Permission::Owner,
                object: Object::new(
                    ObjectType::Server,
                    crate::server::bootstrap_membership::DEPLOYMENT_SERVER_ID,
                ),
            },
        ))
        .await
        .expect("owner check")
        .allowed
}

async fn owns_a_space(state: &AppState, spaces_jid: &BareJid, account: &BareJid) -> bool {
    state
        .pubsub_storage
        .list_entity_affiliations(spaces_jid, account)
        .await
        .expect("affiliations")
        .into_iter()
        .any(|(_, affiliation)| matches!(affiliation, Affiliation::Owner))
}

/// An administrator removed from a tenant's manifest loses the authority its
/// provisioning gave it: the deployment `owner` relation, the Owner
/// affiliations seeded on the tenant's Spaces nodes, and the community-owner
/// gate; the administrators that remain keep theirs.
#[tokio::test]
async fn an_administrator_removed_by_a_reload_loses_its_authority() {
    let dir = tempfile::tempdir().expect("tenants directory");
    write_manifest(dir.path(), "example.waddle.social", &["alice", "bob"]).await;
    let (digest, manifests) = load_tenant_manifests_with_digest(dir.path())
        .await
        .expect("manifests")
        .expect("tenants directory exists");
    let state = multi_tenant_state(&manifests, Vec::new()).await;
    let tenant_id = tenant("example.waddle.social");
    let spaces = jid("spaces.example.waddle.social");
    let (alice, bob) = (
        jid("alice@example.waddle.social"),
        jid("bob@example.waddle.social"),
    );
    let mut provisioned = seed_every_tenant(&state).await;

    // Provisioned: both own the deployment and the tenant's Spaces, with no
    // account registered for either.
    for account in [&alice, &bob] {
        assert!(is_deployment_owner(&state, &tenant_id, account.as_str()).await);
        assert!(owns_a_space(&state, &spaces, account).await);
        let scope = state
            .tenant_scope_for_account(account)
            .expect("tenant scope");
        assert!(scope.admits_admin(account));
        assert!(crate::admin::is_tenant_community_owner(&state, &scope, account).await);
    }

    // The manifest drops bob.
    write_manifest(dir.path(), "example.waddle.social", &["alice"]).await;
    let mut last_digest = Some(digest);
    reconcile_tenants_dir_once(
        dir.path(),
        &mut last_digest,
        &state.tenant_resolver,
        None,
        None,
    )
    .await
    .expect("reload");
    provision_new_tenants(
        &state,
        &state.pubsub_storage,
        &state.room_registry,
        &mut provisioned,
    )
    .await;

    assert!(is_deployment_owner(&state, &tenant_id, alice.as_str()).await);
    assert!(owns_a_space(&state, &spaces, &alice).await);
    assert!(
        !is_deployment_owner(&state, &tenant_id, bob.as_str()).await,
        "the removed administrator no longer owns the deployment"
    );
    assert!(
        !owns_a_space(&state, &spaces, &bob).await,
        "its Owner affiliations are cleared"
    );
    let scope = state.tenant_scope_for_account(&bob).expect("tenant scope");
    assert!(!scope.admits_admin(&bob));
    assert!(
        !crate::admin::is_tenant_community_owner(&state, &scope, &bob).await,
        "it no longer passes the community-owner gate"
    );
    assert!(scope.admits_admin(&alice));
}

/// The default tenant of a multi-tenant deployment reads its administrators
/// from its own manifest, not from the deployment's `WADDLE_SERVER_ADMINS`.
#[tokio::test]
async fn the_default_tenant_reads_its_admins_from_its_manifest() {
    let state = multi_tenant_state(
        &[manifest("localhost", &["manifest-admin"])],
        vec![jid("env-admin@localhost")],
    )
    .await;
    let scope = state.default_tenant_scope();
    assert!(scope.admits_admin(&jid("manifest-admin@localhost")));
    assert!(
        !scope.admits_admin(&jid("env-admin@localhost")),
        "the environment's administrators do not outrank the manifest"
    );
}
