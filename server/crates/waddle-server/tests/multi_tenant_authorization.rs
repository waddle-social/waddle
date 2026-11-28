//! Multi-tenant authorization: every decision about a tenant's resource is
//! made in that tenant's own authorization store, with that tenant's own
//! owners, whichever tenant the account that asks belongs to.
//!
//! Two tenants share the server: `example.com`, the fixture's default
//! tenant (rooms at `muc.example.com`, Spaces at `spaces.example.com`), and
//! `b.example` (rooms at `muc.b.example`, Spaces at `spaces.b.example`).
//! Each has its own OpenFGA store on the in-process OpenFGA server, or its
//! own rows of the local backend's `permission_tuples`.
#![cfg(feature = "test-support")]

use std::sync::Arc;

use jid::BareJid;
use kameo::actor::Spawn;
use kameo::error::SendError;
use waddle_broker_core::identity::TenantId;
use waddle_server::admin::is_community_owner;
use waddle_server::db::{Database, MigrationRunner};
use waddle_server::permissions::host_grant::{
    IssuancePolicy, PrincipalPolicy, ServedAccountDomains,
};
use waddle_server::permissions::{
    AttachTenantResolver, AuthzCallerRole, CheckPermission, DeleteTuple, ForResource, ForTenant,
    InProcessOpenFgaServer, ListSubjects, Object, ObjectType, OpenFgaConfig,
    OpenFgaPermissionBackend, Permission, PermissionActor, PermissionBackend, PermissionError,
    Relation, Subject, SubjectType, Tuple, WriteTuple,
};
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::server::tenant_routing::{ResolvedTenant, TenantHostResolver};
use waddle_server::test_support::{
    managed_channel_join_affiliation, seed_created_space_owners,
    websocket_state_with_tenants_deciding_in, PermissionDurableMembershipSource, WebSocketState,
};
use waddle_xmpp::identity::CanonicalDomain;
use waddle_xmpp::muc::affiliation::DurableMembershipSource;
use waddle_xmpp::pubsub::Affiliation as PubSubAffiliation;
use waddle_xmpp::Affiliation;

const TENANT_A: &str = "example.com";
const TENANT_B: &str = "b.example";

fn tenant(id: &str) -> TenantId {
    TenantId::parse(id).expect("tenant id")
}

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("bare JID")
}

fn manifest(tenant_id: &str, owners: &[&str]) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        openfga_store_id: None,
        openfga_model_id: None,
        owners: owners.iter().map(|owner| (*owner).to_owned()).collect(),
        placement_mode: None,
        hostnames: vec![tenant_id.to_owned()],
        auth_providers: Vec::new(),
        cors_origins: Vec::new(),
        federation: TenantFederationSpec::default(),
    }
}

/// `example.com` is owned by `alice`, `b.example` by `bob`.
fn manifests() -> Vec<TenantManifestSpec> {
    vec![manifest(TENANT_A, &["alice"]), manifest(TENANT_B, &["bob"])]
}

/// The routing table the fixture builds from [`manifests`], for an actor
/// built outside a WebSocket state.
fn resolver() -> Arc<TenantHostResolver> {
    use std::str::FromStr;
    let fallback = ResolvedTenant::from_static_defaults(
        tenant(TENANT_A),
        "http://example.com",
        &url::Url::parse("ws://example.com/ws").expect("ws url"),
        jid::DomainPart::from_str(TENANT_A).expect("domain"),
        jid::DomainPart::from_str("muc.example.com").expect("muc domain"),
        jid("spaces.example.com"),
        Vec::new(),
    )
    .expect("fallback tenant");
    Arc::new(TenantHostResolver::multi_tenant(fallback, &manifests()).expect("resolver"))
}

/// A permission actor over the in-process OpenFGA server, with a store for
/// each tenant.
async fn openfga_permissions(openfga: &InProcessOpenFgaServer) -> PermissionActor {
    let backend = OpenFgaPermissionBackend::new(OpenFgaConfig {
        endpoint: openfga.endpoint().to_owned(),
        bearer_token: None,
        caller_role: AuthzCallerRole::Broker,
        pinned_model_version: None,
    })
    .expect("OpenFGA backend");
    for id in [TENANT_A, TENANT_B] {
        backend
            .provision_tenant_store(&tenant(id))
            .await
            .expect("provision the tenant's store");
    }
    PermissionActor::from_permission_backend_named(
        "openfga",
        tenant(TENANT_A),
        Arc::new(backend.with_caller_role(AuthzCallerRole::Cell)),
    )
}

async fn state_on_openfga(openfga: &InProcessOpenFgaServer) -> Arc<WebSocketState> {
    websocket_state_with_tenants_deciding_in(&manifests(), Some(openfga_permissions(openfga).await))
        .await
}

async fn write(state: &WebSocketState, tenant_id: &str, tuple: Tuple) {
    state
        .deps
        .app_state
        .permission_actor
        .ask(ForTenant::new(tenant(tenant_id), WriteTuple { tuple }))
        .await
        .expect("write the tuple in the tenant's store");
}

fn deployment_owner(account: &str) -> Tuple {
    Tuple::new(
        Object::new(ObjectType::Server, "deployment"),
        Relation::new("owner"),
        Subject::user(account),
    )
}

/// The privilege escalation this fixes: a join decided the deployment
/// ownership of a room's tenant from the joining account's own store, so
/// the owner of one tenant entered every open room of another as its
/// owner. The room's tenant decides now, and the owner of another tenant
/// holds nothing there.
#[tokio::test]
async fn an_owner_of_another_tenant_holds_no_standing_in_this_tenants_rooms() {
    let openfga = InProcessOpenFgaServer::start()
        .await
        .expect("start in-process OpenFGA");
    let state = state_on_openfga(&openfga).await;
    write(&state, TENANT_A, deployment_owner("alice@example.com")).await;
    write(&state, TENANT_B, deployment_owner("bob@b.example")).await;

    let room_a = jid("general@muc.example.com");
    let room_b = jid("general@muc.b.example");
    let affiliation = |room: BareJid, account: &'static str| {
        let state = Arc::clone(&state);
        async move {
            managed_channel_join_affiliation(&state, &room, "general", &jid(account), false)
                .await
                .expect("the join is decided")
        }
    };

    assert_eq!(
        affiliation(room_a.clone(), "bob@b.example").await,
        None,
        "the owner of b.example must not own an open room of example.com"
    );
    assert_eq!(
        affiliation(room_a, "alice@example.com").await,
        Some(Affiliation::Owner)
    );
    assert_eq!(
        affiliation(room_b.clone(), "alice@example.com").await,
        None,
        "the owner of example.com must not own an open room of b.example"
    );
    assert_eq!(
        affiliation(room_b, "bob@b.example").await,
        Some(Affiliation::Owner)
    );
}

/// A room's durable membership and a channel's parents are read from the
/// store of the room's tenant: a channel identifier another tenant uses as
/// well names another channel there.
#[tokio::test]
async fn channel_and_space_listings_come_from_the_resource_tenants_store() {
    let openfga = InProcessOpenFgaServer::start()
        .await
        .expect("start in-process OpenFGA");
    let state = state_on_openfga(&openfga).await;
    let channel = Object::new(ObjectType::Channel, "general");
    for (tenant_id, member, space) in [
        (TENANT_A, "alice@example.com", "lobby"),
        (TENANT_B, "bob@b.example", "elsewhere"),
    ] {
        write(
            &state,
            tenant_id,
            Tuple::new(
                channel.clone(),
                Relation::new("member"),
                Subject::user(member),
            ),
        )
        .await;
        write(
            &state,
            tenant_id,
            Tuple::new(
                channel.clone(),
                Relation::new("parent"),
                Subject::userset(SubjectType::Space, space, ""),
            ),
        )
        .await;
    }

    let source =
        PermissionDurableMembershipSource::new(state.deps.app_state.permission_actor.clone());
    let room_a = jid("general@muc.example.com");
    let room_b = jid("general@muc.b.example");
    assert_eq!(
        source
            .list_durable_member_jids(&room_a, "lobby", "general")
            .await
            .expect("members of example.com's room"),
        vec![jid("alice@example.com")]
    );
    assert_eq!(
        source
            .list_durable_member_jids(&room_b, "elsewhere", "general")
            .await
            .expect("members of b.example's room"),
        vec![jid("bob@b.example")]
    );

    for (room, space) in [(room_a, "lobby"), (room_b, "elsewhere")] {
        let parents = state
            .deps
            .app_state
            .permission_actor
            .ask(ForResource::new(
                room.clone(),
                ListSubjects {
                    object: channel.clone(),
                    relation: Relation::new("parent"),
                },
            ))
            .await
            .expect("the channel's parents");
        let parents: Vec<String> = parents.into_iter().map(|parent| parent.id).collect();
        assert_eq!(parents, vec![space.to_owned()], "parents of {room}");
    }
}

async fn space_affiliations(
    state: &WebSocketState,
    spaces_jid: &BareJid,
    node: &str,
) -> Vec<(BareJid, PubSubAffiliation)> {
    let mut affiliations = state
        .deps
        .protocol
        .pubsub_storage
        .list_node_affiliations(spaces_jid, node)
        .await
        .expect("the node's affiliations");
    affiliations.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    affiliations
}

/// A Space created on a tenant's Spaces service is seeded with that
/// tenant's owners and its creator, an account of that tenant, and with no
/// owner of another tenant.
#[tokio::test]
async fn a_new_space_is_owned_by_its_tenants_owners_and_its_creator() {
    let openfga = InProcessOpenFgaServer::start()
        .await
        .expect("start in-process OpenFGA");
    let state = state_on_openfga(&openfga).await;
    let storage = &state.deps.protocol.pubsub_storage;
    for (spaces, node, creator) in [
        ("spaces.b.example", "lounge", "carol@b.example"),
        ("spaces.example.com", "hall", "dave@example.com"),
    ] {
        let spaces_jid = jid(spaces);
        storage
            .get_or_create_node(&spaces_jid, node)
            .await
            .expect("create the Space node");
        seed_created_space_owners(&state, &spaces_jid, node, &jid(creator)).await;
    }

    assert_eq!(
        space_affiliations(&state, &jid("spaces.b.example"), "lounge").await,
        vec![
            (jid("bob@b.example"), PubSubAffiliation::Owner),
            (jid("carol@b.example"), PubSubAffiliation::Owner),
        ],
        "b.example's Space is owned by b.example's owner and its creator only"
    );
    assert_eq!(
        space_affiliations(&state, &jid("spaces.example.com"), "hall").await,
        vec![
            (jid("alice@example.com"), PubSubAffiliation::Owner),
            (jid("dave@example.com"), PubSubAffiliation::Owner),
        ],
        "example.com's Space is owned by example.com's owner and its creator only"
    );
}

/// The community owner of a tenant is one of its own owners, or holds an
/// owner affiliation on its own Spaces service.
#[tokio::test]
async fn community_owners_are_decided_per_tenant() {
    let openfga = InProcessOpenFgaServer::start()
        .await
        .expect("start in-process OpenFGA");
    let state = state_on_openfga(&openfga).await;
    let app_state = &state.deps.app_state;

    assert!(is_community_owner(app_state, &jid("alice@example.com")).await);
    assert!(is_community_owner(app_state, &jid("bob@b.example")).await);
    assert!(!is_community_owner(app_state, &jid("alice@b.example")).await);
    assert!(!is_community_owner(app_state, &jid("bob@example.com")).await);

    // An owner affiliation on another tenant's Spaces service owns nothing.
    let storage = &state.deps.protocol.pubsub_storage;
    let spaces_a = jid("spaces.example.com");
    let spaces_b = jid("spaces.b.example");
    let erin = jid("erin@b.example");
    for spaces in [&spaces_a, &spaces_b] {
        storage
            .get_or_create_node(spaces, "general")
            .await
            .expect("create the Space node");
    }
    storage
        .set_affiliation(&spaces_a, "general", &erin, PubSubAffiliation::Owner)
        .await
        .expect("owner affiliation on example.com's Space");
    assert!(!is_community_owner(app_state, &erin).await);
    storage
        .set_affiliation(&spaces_b, "general", &erin, PubSubAffiliation::Owner)
        .await
        .expect("owner affiliation on b.example's Space");
    assert!(is_community_owner(app_state, &erin).await);
}

async fn local_permissions() -> kameo::actor::ActorRef<PermissionActor> {
    let db = Database::in_memory("multi-tenant-authorization")
        .await
        .expect("database");
    MigrationRunner::single().run(&db).await.expect("migrate");
    let actor = PermissionActor::spawn(PermissionActor::new_for_tests(Arc::new(db)));
    actor
        .ask(AttachTenantResolver(resolver()))
        .await
        .expect("attach the multi-tenant resolver");
    actor
}

async fn allowed(
    actor: &kameo::actor::ActorRef<PermissionActor>,
    tenant_id: &str,
    account: &str,
    permission: Permission,
    object: Object,
) -> bool {
    actor
        .ask(ForTenant::new(
            tenant(tenant_id),
            CheckPermission {
                subject: Subject::user(account),
                permission,
                object,
            },
        ))
        .await
        .expect("check")
        .allowed
}

/// The local backend keeps each tenant's tuples apart in
/// `permission_tuples`: a tuple of one tenant is invisible to another, the
/// same tuple may be held by both, and deleting it from one leaves the
/// other's.
#[tokio::test]
async fn the_local_backend_keeps_each_tenants_store_apart() {
    let actor = local_permissions().await;
    let channel = Object::new(ObjectType::Channel, "general");
    let member = || {
        Tuple::new(
            channel.clone(),
            Relation::new("member"),
            Subject::user("alice@example.com"),
        )
    };
    actor
        .ask(ForTenant::new(
            tenant(TENANT_A),
            WriteTuple { tuple: member() },
        ))
        .await
        .expect("write in example.com");
    assert!(
        allowed(
            &actor,
            TENANT_A,
            "alice@example.com",
            Permission::Member,
            channel.clone()
        )
        .await
    );
    assert!(
        !allowed(
            &actor,
            TENANT_B,
            "alice@example.com",
            Permission::Member,
            channel.clone()
        )
        .await,
        "example.com's tuple must not be visible in b.example's store"
    );

    actor
        .ask(ForTenant::new(
            tenant(TENANT_B),
            WriteTuple { tuple: member() },
        ))
        .await
        .expect("the same tuple in b.example's store");
    actor
        .ask(ForTenant::new(
            tenant(TENANT_A),
            DeleteTuple { tuple: member() },
        ))
        .await
        .expect("delete from example.com");
    assert!(
        !allowed(
            &actor,
            TENANT_A,
            "alice@example.com",
            Permission::Member,
            channel.clone()
        )
        .await
    );
    assert!(
        allowed(
            &actor,
            TENANT_B,
            "alice@example.com",
            Permission::Member,
            channel.clone()
        )
        .await,
        "deleting example.com's tuple must leave b.example's"
    );
    let listed = actor
        .ask(ForTenant::new(
            tenant(TENANT_A),
            ListSubjects {
                object: channel,
                relation: Relation::new("member"),
            },
        ))
        .await
        .expect("list example.com's members");
    assert!(listed.is_empty());
}

fn handler_error<M>(error: SendError<M, PermissionError>) -> PermissionError {
    match error {
        SendError::HandlerError(error) => error,
        _ => panic!("the actor did not decide the operation"),
    }
}

/// On a multi-tenant deployment an operation that names no tenant, or a
/// tenant or a resource no tenant of the deployment serves, is refused
/// rather than decided in some store.
#[tokio::test]
async fn untenanted_operations_fail_closed_in_multi_tenant_mode() {
    let openfga = InProcessOpenFgaServer::start()
        .await
        .expect("start in-process OpenFGA");
    for actor in [local_permissions().await, {
        let actor = PermissionActor::spawn(openfga_permissions(&openfga).await);
        actor
            .ask(AttachTenantResolver(resolver()))
            .await
            .expect("attach the multi-tenant resolver");
        actor
    }] {
        let check = || CheckPermission {
            subject: Subject::user("alice@example.com"),
            permission: Permission::Owner,
            object: Object::new(ObjectType::Server, "deployment"),
        };
        assert!(matches!(
            handler_error(actor.ask(check()).await.expect_err("bare check")),
            PermissionError::TenantRequired
        ));
        assert!(matches!(
            handler_error(
                actor
                    .ask(WriteTuple {
                        tuple: deployment_owner("alice@example.com"),
                    })
                    .await
                    .expect_err("bare write")
            ),
            PermissionError::TenantRequired
        ));
        assert!(matches!(
            handler_error(
                actor
                    .ask(ForTenant::new(tenant("c.example"), check()))
                    .await
                    .expect_err("unserved tenant")
            ),
            PermissionError::UnknownTenant
        ));
        assert!(matches!(
            handler_error(
                actor
                    .ask(ForResource::new(jid("general@muc.c.example"), check()))
                    .await
                    .expect_err("unserved resource")
            ),
            PermissionError::UnknownTenant
        ));
        assert!(
            !actor
                .ask(ForResource::new(jid("general@muc.example.com"), check()))
                .await
                .expect("a served resource is decided")
                .allowed
        );
    }
}

/// A tenant's store issues a privileged relation to that tenant's own
/// accounts only: the account of another tenant of this deployment, the
/// default tenant's included, is a remote principal there and never an
/// owner.
#[tokio::test]
async fn another_tenants_account_is_never_issued_privilege_in_this_tenants_store() {
    let openfga = InProcessOpenFgaServer::start()
        .await
        .expect("start in-process OpenFGA");
    // As a replica issues: for the default tenant's account domain.
    let principals = PrincipalPolicy::new(
        ServedAccountDomains::new([CanonicalDomain::parse_canonical(TENANT_A).expect("domain")]),
        None,
    );
    let policy = IssuancePolicy::for_principals(
        &principals,
        [
            CanonicalDomain::parse_canonical("muc.example.com").expect("muc"),
            CanonicalDomain::parse_canonical("spaces.example.com").expect("spaces"),
        ],
    )
    .expect("issuance policy");
    let actor = PermissionActor::spawn(
        openfga_permissions(&openfga)
            .await
            .with_privileged_issuance(policy),
    );
    actor
        .ask(AttachTenantResolver(resolver()))
        .await
        .expect("attach the multi-tenant resolver");
    let owner = |account: &str| {
        Tuple::new(
            Object::new(ObjectType::Channel, "general"),
            Relation::new("owner"),
            Subject::user(account),
        )
    };
    let issue = |tenant_id: &str, account: &str| {
        actor.ask(ForTenant::new(
            tenant(tenant_id),
            WriteTuple {
                tuple: owner(account),
            },
        ))
    };

    issue(TENANT_A, "alice@example.com")
        .await
        .expect("example.com's account owns example.com's channel");
    issue(TENANT_B, "bob@b.example")
        .await
        .expect("b.example's account owns b.example's channel");
    for (tenant_id, account) in [(TENANT_A, "bob@b.example"), (TENANT_B, "alice@example.com")] {
        assert!(
            matches!(
                handler_error(issue(tenant_id, account).await.expect_err("refused")),
                PermissionError::UntrustedPrivilegedSubject
            ),
            "{account} must not be issued an owner relation in {tenant_id}'s store"
        );
    }
}
