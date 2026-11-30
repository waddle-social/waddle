//! Managed-room affiliations across tenants of one server process.
//!
//! The server hosts `example.com` (the default tenant), `rawkode.chat` and
//! `stranger.test`; `example.com` and `rawkode.chat` federate. A channel
//! affiliation is a tuple about the room's channel and belongs in the
//! authorization store of the tenant running the room, whichever home the
//! account has. An account of another local tenant the room's tenant does not
//! federate with is refused: that tenant keeps its own grants on its own
//! channel of the same id.

use super::{
    execute_muc_membership, EffectOutcome, GetSnapshot, MucMembershipMutation, WebSocketState,
};
use crate::permissions::{
    AuthzCallerRole, ForTenant, ListSubjects, Object as AuthzObject, ObjectType as AuthzObjectType,
    PermissionActor, Relation as AuthzRelation, Subject as AuthzSubject,
};
use crate::server::routes::websocket::test_state::{
    create_test_websocket_state_with_ingress_factory, empty_extension_manager, TestStateOverrides,
};
use crate::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use kameo::actor::Spawn;
use std::sync::Arc;
use waddle_broker_core::identity::TenantId;
use waddle_broker_core::permission::PermissionBackend;

fn manifest(tenant_id: &str, host: &str, peers: &[&str]) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        openfga_store_id: None,
        openfga_model_id: None,
        owners: Vec::new(),
        placement_mode: None,
        hostnames: vec![host.to_owned()],
        auth_providers: Vec::new(),
        cors_origins: Vec::new(),
        federation: TenantFederationSpec {
            peers: peers.iter().map(|peer| (*peer).to_owned()).collect(),
        },
        rooms: None,
    }
}

fn tenant_id(id: &str) -> TenantId {
    TenantId::parse(id).expect("tenant id")
}

/// A state whose authorization stores are one per tenant, as a multi-tenant
/// deployment runs them.
async fn tenant_stores_state() -> Arc<WebSocketState> {
    use std::str::FromStr;
    let db_pool = Arc::new(
        crate::db::DatabasePool::try_new(
            crate::db::DatabaseConfig::default(),
            crate::db::PoolConfig,
        )
        .await
        .expect("db pool"),
    );
    let mut app_state = crate::server::AppState::new(Arc::clone(&db_pool));
    let fallback = crate::server::tenant_routing::ResolvedTenant::from_static_defaults(
        tenant_id("example.com"),
        "http://example.com",
        &url::Url::parse("ws://example.com/ws").expect("ws url"),
        jid::DomainPart::from_str("example.com").expect("domain"),
        jid::DomainPart::from_str("muc.example.com").expect("muc domain"),
        jid::BareJid::from_str("spaces.example.com").expect("spaces jid"),
        Vec::new(),
    )
    .expect("fallback tenant");
    let resolver = Arc::new(
        crate::server::tenant_routing::TenantHostResolver::multi_tenant(
            fallback,
            &[
                manifest("example.com", "example.com", &["rawkode.chat"]),
                manifest("rawkode.chat", "waddle.rawkode.chat", &["example.com"]),
                manifest("stranger.test", "stranger.test", &[]),
            ],
        )
        .expect("tenant manifests"),
    );
    let broker = Arc::new(
        crate::permissions::TenantSpiceDbPermissionBackend::in_memory(AuthzCallerRole::Broker),
    );
    for tenant in ["example.com", "rawkode.chat", "stranger.test"] {
        broker
            .provision_tenant_store(&tenant_id(tenant))
            .await
            .expect("tenant store");
    }
    app_state.tenant_resolver = Arc::clone(&resolver);
    app_state.permission_actor = PermissionActor::spawn(
        PermissionActor::from_permission_backend(tenant_id("example.com"), broker)
            .with_tenant_resolver(resolver),
    );
    create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            db_pool: Some(db_pool),
            app_state: Some(Arc::new(app_state)),
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await
}

/// The accounts holding `relation` on channel `chan` in `tenant`'s store.
async fn holders(state: &WebSocketState, tenant: &str, relation: &str) -> Vec<String> {
    state
        .deps
        .app_state
        .permission_actor
        .ask(ForTenant::new(
            tenant_id(tenant),
            ListSubjects {
                object: AuthzObject::new(AuthzObjectType::Channel, "chan"),
                relation: AuthzRelation::new(relation),
            },
        ))
        .await
        .expect("list subjects")
        .into_iter()
        .map(|subject: AuthzSubject| subject.id)
        .collect()
}

async fn grant(state: &WebSocketState, room: &str, account: &str) -> Result<(), String> {
    super::super::super::iq::persist_managed_channel_affiliation(
        state,
        &room.parse().expect("room"),
        &account.parse().expect("account"),
        waddle_xmpp::Affiliation::Member,
    )
    .await
}

#[tokio::test]
async fn a_remote_account_is_recorded_in_the_store_of_the_room_tenant() {
    let state = tenant_stores_state().await;
    grant(&state, "chan@muc.rawkode.chat", "bob@remote.test")
        .await
        .expect("grant");
    assert_eq!(
        holders(&state, "rawkode.chat", "member").await,
        ["bob@remote.test"]
    );
    assert!(holders(&state, "example.com", "member").await.is_empty());
}

#[tokio::test]
async fn an_account_of_the_room_tenant_is_recorded_in_its_store() {
    let state = tenant_stores_state().await;
    grant(&state, "chan@muc.rawkode.chat", "bob@rawkode.chat")
        .await
        .expect("grant");
    assert_eq!(
        holders(&state, "rawkode.chat", "member").await,
        ["bob@rawkode.chat"]
    );
    assert!(holders(&state, "example.com", "member").await.is_empty());
}

#[tokio::test]
async fn a_federated_tenant_account_is_recorded_in_the_room_tenant_store() {
    let state = tenant_stores_state().await;
    grant(&state, "chan@muc.example.com", "bob@rawkode.chat")
        .await
        .expect("grant");
    assert_eq!(
        holders(&state, "example.com", "member").await,
        ["bob@rawkode.chat"]
    );
    assert!(holders(&state, "rawkode.chat", "member").await.is_empty());
}

#[tokio::test]
async fn an_account_of_another_local_tenant_is_refused() {
    let state = tenant_stores_state().await;
    // `stranger.test` does not federate with either tenant.
    for (room, account) in [
        ("chan@muc.rawkode.chat", "eve@stranger.test"),
        ("chan@muc.example.com", "eve@stranger.test"),
    ] {
        assert!(
            grant(&state, room, account).await.is_err(),
            "{account} in {room}"
        );
    }
    for tenant in ["example.com", "rawkode.chat", "stranger.test"] {
        assert!(
            holders(&state, tenant, "member").await.is_empty(),
            "{tenant} holds no grant"
        );
    }
}

#[tokio::test]
async fn an_invite_never_admits_an_account_of_another_local_tenant() {
    let state = tenant_stores_state().await;
    let room: jid::BareJid = "chan@muc.rawkode.chat".parse().expect("room");
    let invitee: jid::BareJid = "eve@stranger.test".parse().expect("invitee");
    let actor = state
        .deps
        .protocol
        .room_registry
        .ask(waddle_xmpp::muc::room_registry_actor::CreateRoom {
            room_jid: room.clone(),
            waddle_id: "w".to_owned(),
            channel_id: "chan".to_owned(),
            config: waddle_xmpp::muc::RoomConfig {
                members_only: true,
                ..waddle_xmpp::muc::RoomConfig::default()
            },
        })
        .await
        .expect("members-only room");
    let deps = crate::server::routes::websocket::interpret_loop::build_interpret_deps(&state, None);
    let outcome = execute_muc_membership(
        MucMembershipMutation {
            room,
            invitee: invitee.clone(),
            actor: actor.clone(),
            previous_affiliation: waddle_xmpp::Affiliation::None,
        },
        &deps,
    )
    .await;
    assert!(
        matches!(outcome, EffectOutcome::Unavailable),
        "the invite grants nothing"
    );
    assert_eq!(
        actor
            .ask(GetSnapshot)
            .await
            .expect("snapshot")
            .room
            .affiliation(&invitee),
        waddle_xmpp::Affiliation::None,
        "the room actor keeps no membership for the refused account"
    );
    for tenant in ["example.com", "rawkode.chat", "stranger.test"] {
        assert!(holders(&state, tenant, "member").await.is_empty());
    }
}

/// What a write for a room of a non-default tenant leaves must be what the
/// room's membership reads find: the writes land in the room tenant's store,
/// so the reads cannot stay on the default one.
#[tokio::test]
async fn affiliations_written_for_a_non_default_tenant_room_are_read_back() {
    use waddle_xmpp::muc::affiliation::DurableMembershipSource;
    let state = tenant_stores_state().await;
    grant(&state, "chan@muc.rawkode.chat", "bob@rawkode.chat")
        .await
        .expect("local member");
    grant(&state, "chan@muc.rawkode.chat", "guest@remote.test")
        .await
        .expect("remote member");

    let room: jid::BareJid = "chan@muc.rawkode.chat".parse().expect("room");
    let source = crate::server::durable_membership::PermissionDurableMembershipSource::new(
        state.deps.app_state.permission_actor.clone(),
    );
    source.attach_tenant_resolver(Arc::clone(&state.deps.app_state.tenant_resolver));
    let members = source
        .list_durable_member_jids_for_room(&room, "w", "chan")
        .await
        .expect("durable members");
    assert_eq!(
        members,
        [
            "bob@rawkode.chat".parse::<jid::BareJid>().expect("bob"),
            "guest@remote.test".parse().expect("guest"),
        ]
    );

    let affiliations = crate::admin::channels::explicit_channel_affiliations_for_jids(
        &state.deps.app_state,
        &room,
        [
            "bob@rawkode.chat".parse().expect("bob"),
            "guest@remote.test".parse().expect("guest"),
            "nobody@remote.test".parse().expect("nobody"),
        ],
    )
    .await
    .expect("explicit affiliations");
    assert_eq!(
        affiliations
            .into_iter()
            .map(|(_, affiliation)| affiliation)
            .collect::<Vec<_>>(),
        [
            waddle_xmpp::Affiliation::Member,
            waddle_xmpp::Affiliation::Member,
            waddle_xmpp::Affiliation::None,
        ]
    );
}

fn members_only_channel(id: &str) -> crate::server::xmpp_channels::XmppChannelRecord {
    crate::server::xmpp_channels::XmppChannelRecord {
        id: id.to_owned(),
        name: id.to_owned(),
        description: None,
        channel_type: "chat".to_owned(),
        position: 0,
        is_default: false,
        pin_permission: waddle_xmpp::muc::PinPermission::Anyone,
        members_only: true,
        public_room: false,
        federated: true,
        created_at: "2026-06-21T00:00:00Z".to_owned(),
        updated_at: None,
    }
}

/// Whether `account` may enter the members-only room `room`, as the join and
/// archive gates decide it.
async fn may_enter(state: &WebSocketState, room: &str, account: &str) -> bool {
    use crate::server::routes::websocket::handlers::presence::{
        resolve_managed_channel_entry_access, RoomArchiveAccess,
    };
    let room: jid::BareJid = room.parse().expect("room");
    let account: jid::BareJid = account.parse().expect("account");
    match resolve_managed_channel_entry_access(
        state,
        &room,
        &account,
        &members_only_channel("chan"),
        true,
    )
    .await
    {
        RoomArchiveAccess::Allowed => true,
        RoomArchiveAccess::Denied => false,
        RoomArchiveAccess::Error => panic!("{account} in {room}: the gate failed"),
    }
}

async fn ban(state: &WebSocketState, room: &str, account: &str) {
    super::super::super::iq::persist_managed_channel_affiliation(
        state,
        &room.parse().expect("room"),
        &account.parse().expect("account"),
        waddle_xmpp::Affiliation::Outcast,
    )
    .await
    .expect("ban");
}

/// A grant lands in the store of the tenant running the room, so the join
/// gate must read that store: an account of a federated tenant or of another
/// server, invited under either of two tenants, enters exactly the room it
/// was invited to, and a ban there is seen.
#[tokio::test]
async fn join_admission_reads_the_store_of_the_room_tenant() {
    let state = tenant_stores_state().await;
    grant(&state, "chan@muc.example.com", "bob@rawkode.chat")
        .await
        .expect("federated invite under the default tenant");
    grant(&state, "chan@muc.rawkode.chat", "guest@remote.test")
        .await
        .expect("remote invite under the second tenant");

    assert!(may_enter(&state, "chan@muc.example.com", "bob@rawkode.chat").await);
    assert!(may_enter(&state, "chan@muc.rawkode.chat", "guest@remote.test").await);
    // The channel of the same id at the other tenant never admits them.
    assert!(!may_enter(&state, "chan@muc.rawkode.chat", "bob@rawkode.chat").await);
    assert!(!may_enter(&state, "chan@muc.example.com", "guest@remote.test").await);
    assert!(!may_enter(&state, "chan@muc.example.com", "nobody@remote.test").await);

    ban(&state, "chan@muc.example.com", "bob@rawkode.chat").await;
    ban(&state, "chan@muc.rawkode.chat", "guest@remote.test").await;
    assert!(!may_enter(&state, "chan@muc.example.com", "bob@rawkode.chat").await);
    assert!(!may_enter(&state, "chan@muc.rawkode.chat", "guest@remote.test").await);
}

/// The channel administration commands and the room's affiliation IQs both
/// write the room tenant's store, and every reader sees what either wrote.
#[tokio::test]
async fn an_admin_command_ban_is_visible_to_durable_membership_and_the_join_gate() {
    use waddle_xmpp::muc::affiliation::DurableMembershipSource;
    let state = tenant_stores_state().await;
    let room: jid::BareJid = "chan@muc.rawkode.chat".parse().expect("room");
    let bob: jid::BareJid = "bob@rawkode.chat".parse().expect("bob");
    let guest: jid::BareJid = "guest@remote.test".parse().expect("guest");
    let source = crate::server::durable_membership::PermissionDurableMembershipSource::new(
        state.deps.app_state.permission_actor.clone(),
    );
    source.attach_tenant_resolver(Arc::clone(&state.deps.app_state.tenant_resolver));
    let durable = || async {
        source
            .list_durable_member_jids_for_room(&room, "w", "chan")
            .await
            .expect("durable members")
    };

    for account in [&bob, &guest] {
        crate::admin::channels::persist_channel_affiliation(
            &state.deps.app_state,
            &room,
            account,
            waddle_xmpp::Affiliation::Member,
        )
        .await
        .unwrap_or_else(|_| panic!("admin command member {account}"));
    }
    assert_eq!(durable().await, [bob.clone(), guest.clone()]);
    assert_eq!(
        holders(&state, "rawkode.chat", "member").await,
        ["bob@rawkode.chat", "guest@remote.test"]
    );
    assert!(holders(&state, "example.com", "member").await.is_empty());
    assert!(may_enter(&state, room.as_str(), "bob@rawkode.chat").await);
    assert!(may_enter(&state, room.as_str(), "guest@remote.test").await);

    crate::admin::channels::persist_channel_affiliation(
        &state.deps.app_state,
        &room,
        &guest,
        waddle_xmpp::Affiliation::Outcast,
    )
    .await
    .unwrap_or_else(|_| panic!("admin command ban"));
    assert_eq!(
        durable().await,
        std::slice::from_ref(&bob),
        "the ban leaves the mirror"
    );
    assert!(!may_enter(&state, room.as_str(), "guest@remote.test").await);
    assert_eq!(
        crate::admin::channels::explicit_channel_affiliations_for_jids(
            &state.deps.app_state,
            &room,
            [guest.clone()],
        )
        .await
        .expect("explicit affiliations")[0]
            .1,
        waddle_xmpp::Affiliation::Outcast
    );

    // An affiliation IQ's write is read back the same way.
    grant(&state, room.as_str(), "guest@remote.test")
        .await
        .expect("affiliation IQ member");
    assert_eq!(durable().await, [bob, guest]);
}

/// A multi-tenant deployment with no tenant running the room's MUC service has
/// no store for it, and nothing falls back to the default one.
#[tokio::test]
async fn a_room_no_tenant_runs_has_no_store_to_read() {
    use waddle_xmpp::muc::affiliation::DurableMembershipSource;
    let state = tenant_stores_state().await;
    let room: jid::BareJid = "chan@muc.nowhere.test".parse().expect("room");
    assert!(state.deps.app_state.room_permissions(&room).is_err());

    let source = crate::server::durable_membership::PermissionDurableMembershipSource::new(
        state.deps.app_state.permission_actor.clone(),
    );
    source.attach_tenant_resolver(Arc::clone(&state.deps.app_state.tenant_resolver));
    assert!(source
        .list_durable_member_jids_for_room(&room, "w", "chan")
        .await
        .is_err());
    assert!(
        crate::admin::channels::explicit_channel_affiliations_for_jids(
            &state.deps.app_state,
            &room,
            ["bob@remote.test".parse().expect("bob")],
        )
        .await
        .is_err()
    );
}
