//! Room listings of a server that hosts several tenants: each lists the
//! rooms of the one tenant it is asked on behalf of, and never those of
//! another (umbrella #2927).
//!
//! `example.com` (the default tenant, MUC service `muc.example.com`) and
//! `tenantb.test` (`muc.tenantb.test`) share one process and one channel
//! catalog table, keyed by tenant.
//!
//! * XEP-0045 §6.3 over S2S: an account at another server that asks a MUC
//!   service for its rooms is told of the rooms of the tenant that runs
//!   the service it addressed. A service no tenant runs lists nothing and
//!   is refused, rather than answered with the default tenant's rooms.
//! * The extension host's channel listing is the invoking account's own
//!   tenant's: the rooms of its catalog, at its MUC service. An invoker no
//!   tenant serves is refused. Its Space listing is likewise the Spaces
//!   service of that tenant, decided by that tenant's authorization store.
#![cfg(feature = "test-support")]

// The fixture serves several suites; each uses a part of it.
#[allow(dead_code, unused_imports)]
#[path = "s2s_inbound_muc_support/mod.rs"]
mod s2s_inbound_muc_support;

use std::sync::Arc;

use jid::BareJid;
use minidom::Element;
use s2s_inbound_muc_support::{error_condition, remote_get, Hosted, Wiring, BOB, MUC};
use waddle_extensions::host_tools::InvocationKind;
use waddle_extensions::PluginId;
use waddle_server::auth::session::Session;
use waddle_server::permissions::{
    ForTenant, Object, ObjectType, Relation, Subject, Tuple, WriteTuple,
};
use waddle_server::s2s::route::RouterLimits;
use waddle_server::server::extension_host_adapter::{
    ExtensionHostAdapter, ExtensionHostAdapterError, ExtensionInvocation,
};
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::test_support::{
    websocket_state_with_tenants, websocket_state_with_tenants_running_s2s, WebSocketState,
};
use waddle_xmpp::pubsub::NodeConfig;
use xmpp_parsers::disco::DiscoItemsResult;

const DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
/// The default tenant's account domain, and tenant B's.
const TENANT_A: &str = "example.com";
const TENANT_B: &str = "tenantb.test";
/// Tenant B's MUC service, and one that no tenant runs.
const MUC_B: &str = "muc.tenantb.test";
const MUC_ORPHAN: &str = "muc.orphan.test";

fn manifests() -> Vec<TenantManifestSpec> {
    [TENANT_A, TENANT_B]
        .into_iter()
        .map(|tenant_id| TenantManifestSpec {
            tenant_id: tenant_id.to_owned(),
            openfga_store_id: None,
            openfga_model_id: None,
            admins: vec![format!("admin@{tenant_id}")],
            placement_mode: None,
            hostnames: vec![tenant_id.to_owned()],
            auth_providers: Vec::new(),
            cors_origins: Vec::new(),
            gif_proxy_origin: None,
            federation: TenantFederationSpec {
                peers: Vec::new(),
                ..Default::default()
            },
            rooms: None,
            ..Default::default()
        })
        .collect()
}

/// Insert a public, federated text channel `id` into the catalog of `tenant`.
async fn catalogue(state: &WebSocketState, tenant: &str, id: &str) {
    let now = chrono::Utc::now().to_rfc3339();
    state
        .deps
        .app_state
        .db_pool
        .global_actor()
        .ask(waddle_server::db::actor::DbExecute {
            sql: "INSERT INTO channels (tenant_id, id, name, description, channel_type, position, \
                  is_default, pin_permission, members_only, public_room, federated, \
                  created_at, updated_at) \
                  VALUES (?, ?, ?, ?, 'text', 0, ?, 'anyone', ?, ?, ?, ?, ?)"
                .to_owned(),
            params: vec![
                tenant.into(),
                id.into(),
                id.into(),
                None::<String>.into(),
                false.into(),
                false.into(),
                true.into(),
                true.into(),
                now.clone().into(),
                now.into(),
            ],
        })
        .await
        .expect("channel catalog row");
}

fn items() -> Element {
    Element::builder("query", DISCO_ITEMS).build()
}

fn listed(answer: &Element) -> Vec<String> {
    assert_eq!(answer.attr("type"), Some("result"), "{answer:?}");
    let query = answer
        .children()
        .find(|child| child.is("query", DISCO_ITEMS))
        .expect("a disco#items result")
        .clone();
    let result = DiscoItemsResult::try_from(query).expect("a disco#items result");
    let mut jids: Vec<String> = result
        .items
        .iter()
        .map(|item| item.jid.to_string())
        .collect();
    jids.sort();
    jids
}

/// A server of two tenants that runs S2S for both of their MUC services
/// (and for one that no tenant runs), with `home-b.test` an admitted peer.
async fn hosted() -> Hosted {
    let wiring = Wiring::new(|spec| {
        spec.local.push(MUC_B);
        spec.local.push(MUC_ORPHAN);
    })
    .await
    .serving_muc(MUC_B)
    .serving_muc(MUC_ORPHAN);
    let state = websocket_state_with_tenants_running_s2s(&manifests(), &wiring.config).await;
    // Both tenants catalogue a room `general`; each also has a room of its
    // own.
    catalogue(&state, TENANT_A, "general").await;
    catalogue(&state, TENANT_A, "alpha").await;
    catalogue(&state, TENANT_B, "general").await;
    catalogue(&state, TENANT_B, "beta").await;
    Hosted::serve(wiring, state, RouterLimits::default()).await
}

#[tokio::test]
async fn a_remote_asker_is_told_the_rooms_of_the_tenant_whose_service_it_addressed() {
    let hosted = hosted().await;

    hosted.peer_sends(remote_get(BOB, MUC, "a", items())).await;
    assert_eq!(
        listed(&hosted.answered("a").await),
        ["alpha@muc.example.com", "general@muc.example.com"],
        "tenant A's service lists tenant A's rooms only"
    );

    hosted
        .peer_sends_to(MUC_B, remote_get(BOB, MUC_B, "b", items()))
        .await;
    assert_eq!(
        listed(&hosted.answered("b").await),
        ["beta@muc.tenantb.test", "general@muc.tenantb.test"],
        "tenant B's service lists tenant B's rooms only"
    );
}

#[tokio::test]
async fn a_service_no_tenant_runs_lists_no_rooms_to_a_remote_asker() {
    let hosted = hosted().await;
    hosted
        .peer_sends_to(MUC_ORPHAN, remote_get(BOB, MUC_ORPHAN, "orphan", items()))
        .await;
    let answer = hosted.answered("orphan").await;
    assert_eq!(answer.attr("type"), Some("error"), "{answer:?}");
    assert_eq!(
        error_condition(&answer).as_deref(),
        Some("item-not-found"),
        "{answer:?}"
    );
    // The answer holds no room of any tenant.
    let text = String::from(&answer);
    for room in ["alpha", "beta", "general"] {
        assert!(!text.contains(room), "{room} told by {text}");
    }
}

fn invocation(account: &str) -> ExtensionInvocation {
    let localpart = account.split('@').next().expect("account localpart");
    let domain = account.split('@').nth(1).expect("account domain");
    ExtensionInvocation {
        tenant_id: waddle_broker_core::identity::TenantId::parse(domain).expect("tenant id"),
        session: Some(Session::new(account, localpart, localpart)),
        actor_jid: format!("{account}/extension")
            .parse()
            .expect("invoking resource"),
        plugin_id: PluginId::try_new("tenant-listing").expect("plugin id"),
        source_room: None,
        kind: InvocationKind::Command,
        provider_room_grants: Vec::new(),
    }
}

/// Make `account` a member of the channel `id` in the authorization store
/// of `tenant`.
async fn member(state: &WebSocketState, tenant: &str, id: &str, account: &str) {
    state
        .deps
        .app_state
        .permission_actor
        .ask(ForTenant::new(
            waddle_broker_core::identity::TenantId::parse(tenant).expect("tenant id"),
            WriteTuple {
                tuple: Tuple::new(
                    Object::new(ObjectType::Channel, id),
                    Relation::new("member"),
                    Subject::user(account),
                ),
            },
        ))
        .await
        .expect("member tuple");
}

#[tokio::test]
async fn the_extension_host_lists_the_channels_of_the_invokers_own_tenant() {
    let state = websocket_state_with_tenants(&manifests()).await;
    catalogue(&state, TENANT_A, "general").await;
    catalogue(&state, TENANT_A, "alpha").await;
    catalogue(&state, TENANT_B, "general").await;
    catalogue(&state, TENANT_B, "beta").await;
    // Each account is a member of every channel of its own tenant's
    // catalog, and of nothing else.
    for (tenant, account) in [
        (TENANT_A, "alice@example.com"),
        (TENANT_B, "bella@tenantb.test"),
    ] {
        for id in ["general", "alpha", "beta"] {
            member(&state, tenant, id, account).await;
        }
    }
    let host = ExtensionHostAdapter::new(Arc::clone(&state));
    let rooms = |channels: Vec<waddle_server::server::extension_host_adapter::HostChannel>| {
        let mut rooms: Vec<String> = channels
            .into_iter()
            .map(|channel| channel.room.to_string())
            .collect();
        rooms.sort();
        rooms
    };

    let a = host
        .list_channels(&invocation("alice@example.com"), 500, 0)
        .await
        .expect("tenant A's channel list");
    assert_eq!(
        rooms(a),
        ["alpha@muc.example.com", "general@muc.example.com"]
    );

    let b = host
        .list_channels(&invocation("bella@tenantb.test"), 500, 0)
        .await
        .expect("tenant B's channel list");
    assert_eq!(
        rooms(b),
        ["beta@muc.tenantb.test", "general@muc.tenantb.test"]
    );
}

#[tokio::test]
async fn the_extension_host_lists_no_channels_for_an_invoker_no_tenant_serves() {
    let state = websocket_state_with_tenants(&manifests()).await;
    catalogue(&state, TENANT_A, "alpha").await;
    let host = ExtensionHostAdapter::new(Arc::clone(&state));

    let stranger = host
        .list_channels(&invocation("mallory@stranger.test"), 500, 0)
        .await;
    assert!(
        matches!(stranger, Err(ExtensionHostAdapterError::NotAuthorized)),
        "{stranger:?}"
    );
    let mut sessionless = invocation("alice@example.com");
    sessionless.session = None;
    let sessionless = host.list_channels(&sessionless, 500, 0).await;
    assert!(
        matches!(sessionless, Err(ExtensionHostAdapterError::NotAuthorized)),
        "{sessionless:?}"
    );
}

/// Create the Space `node` at the Spaces service `service`, and make
/// `account` a member of it in the store of `tenant`.
async fn space(state: &WebSocketState, tenant: &str, service: &str, node: &str, account: &str) {
    let service: BareJid = service.parse().expect("a Spaces service");
    let storage = &state.deps.protocol.pubsub_storage;
    storage
        .get_or_create_node(&service, node)
        .await
        .expect("the Space node");
    storage
        .update_node_config(&service, node, &NodeConfig::spaces_public())
        .await
        .expect("the Space's configuration");
    state
        .deps
        .app_state
        .permission_actor
        .ask(ForTenant::new(
            waddle_broker_core::identity::TenantId::parse(tenant).expect("tenant id"),
            WriteTuple {
                tuple: Tuple::new(
                    Object::new(ObjectType::Space, node),
                    Relation::new("member"),
                    Subject::user(account),
                ),
            },
        ))
        .await
        .expect("member tuple");
}

#[tokio::test]
async fn the_extension_host_lists_the_spaces_of_the_invokers_own_tenant() {
    let state = websocket_state_with_tenants(&manifests()).await;
    space(
        &state,
        TENANT_A,
        "spaces.example.com",
        "alpha",
        "alice@example.com",
    )
    .await;
    space(
        &state,
        TENANT_B,
        "spaces.tenantb.test",
        "beta",
        "bella@tenantb.test",
    )
    .await;
    let host = ExtensionHostAdapter::new(Arc::clone(&state));
    let spaces = |listed: Vec<waddle_server::server::extension_host_adapter::HostSpace>| {
        listed
            .into_iter()
            .map(|space| format!("{}@{}", space.node, space.service))
            .collect::<Vec<_>>()
    };

    let a = host
        .list_spaces(&invocation("alice@example.com"))
        .await
        .expect("tenant A's Space list");
    assert_eq!(spaces(a), ["alpha@spaces.example.com"]);
    let b = host
        .list_spaces(&invocation("bella@tenantb.test"))
        .await
        .expect("tenant B's Space list");
    assert_eq!(spaces(b), ["beta@spaces.tenantb.test"]);

    let stranger = host.list_spaces(&invocation("mallory@stranger.test")).await;
    assert!(
        matches!(stranger, Err(ExtensionHostAdapterError::NotAuthorized)),
        "{stranger:?}"
    );
}
