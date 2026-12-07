//! The lookups a tenant's own rows are read and written through use the
//! database of that tenant (ADR-0022), and a tenant this process does not
//! serve has none: nothing falls back to the deployment's database.
//!
//! - The PubSub store an extension command of a tenant acts on is that
//!   tenant's, the deployment's for the default tenant, and none for a
//!   tenant that is not served.
//! - XEP-0030 disco#items of an account lists the PEP nodes (XEP-0163
//!   §"Node Discovery") its tenant holds, and disco#items of the Spaces
//!   service lists the Spaces (XEP-0503) its tenant holds.
//! - The room bot listing (disco#items node `urn:waddle:room:bots:0`) of a
//!   room reads the bot rows of the room's tenant, where a bot's join
//!   records them.
//! - Destroying a room (XEP-0045 §10.9) deletes the room's bot rows on its
//!   tenant's database and nothing on the deployment's.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use std::sync::Arc;

use jid::{BareJid, FullJid};
use minidom::Element;
use waddle_broker_core::identity::TenantId;
use waddle_extensions::RoomObservationScope;
use waddle_server::db::actor::DbExecute;
use waddle_server::db::{DatabasePool, Value};
use waddle_server::test_support::{
    dispatch_bound_iq, extension_pubsub_storage, make_server_owner,
    websocket_state_with_tenant_extension_managers,
};
use waddle_ws_test_support::stanza::pubsub_publish;
use waddle_xmpp::muc::room_registry_actor::CreateRoom;
use waddle_xmpp::pubsub::{NodeConfig, PubSubItem};

use crate::co_hosted_tenant_federation::Server;
use crate::tenant_owned_support::{count, open_own_databases, TenantOwned, TENANT, TENANT_HOST};
use crate::tenant_scoped_room_observers::{idle_manager, manager, manifests};

const NS_DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
const ROOM_BOTS_NODE: &str = "urn:waddle:room:bots:0";
/// The fixture component's plugin, which each tenant's manager installs.
const FIXTURE: &str = "message-hook-fixture";

fn tenant_id(id: &str) -> TenantId {
    TenantId::parse(id).expect("tenant id")
}

/// Record that the bot of `plugin` posts in `room`, a room of `tenant`, on
/// `db`, as the bot's join does.
async fn record_bot_room(db: &DatabasePool, tenant: &str, room: &str, plugin: &str) {
    db.global_actor()
        .ask(DbExecute {
            sql:
                "INSERT INTO extension_bot_rooms (tenant_id, room_jid, plugin_id) VALUES (?, ?, ?)"
                    .to_owned(),
            params: vec![
                Value::from(tenant.to_owned()),
                Value::from(room.to_owned()),
                Value::from(plugin.to_owned()),
            ],
        })
        .await
        .expect("record the bot's room");
}

/// The bot rows of `room` on `db`.
async fn bot_rows(db: &DatabasePool, room: &str) -> i64 {
    count(
        db.global_actor(),
        "SELECT count(*) FROM extension_bot_rooms WHERE room_jid = ?",
        vec![Value::from(room.to_owned())],
    )
    .await
}

/// The PubSub nodes `owner` has on `db`.
async fn pubsub_nodes(db: &DatabasePool, owner: &str) -> i64 {
    count(
        db.global_actor(),
        "SELECT count(*) FROM pubsub_nodes WHERE owner_jid = ?",
        vec![Value::from(owner.to_owned())],
    )
    .await
}

/// The PubSub nodes `owner` has on the deployment's store.
async fn deployment_pubsub_nodes(owned: &TenantOwned, owner: &str) -> Vec<String> {
    owned
        .server
        .state
        .deps
        .protocol
        .pubsub_storage
        .list_nodes(&owner.parse().expect("owner"))
        .await
        .expect("the deployment's nodes")
}

fn disco_items(node: Option<&str>) -> Element {
    let query = Element::builder("query", NS_DISCO_ITEMS);
    match node {
        Some(node) => query.attr(attr!("node"), node),
        None => query,
    }
    .build()
}

/// The `jid` of each item of a disco#items result.
fn item_jids(reply: &Element) -> Vec<String> {
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    reply
        .get_child("query", NS_DISCO_ITEMS)
        .expect("disco#items payload")
        .children()
        .filter(|item| item.name() == "item")
        .filter_map(|item| item.attr("jid").map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn an_extension_command_acts_on_its_own_tenants_pubsub_store_and_an_unserved_tenant_has_none()
{
    let owned = TenantOwned::open(Server::hosting().await, &[TENANT]).await;
    let state = &owned.server.state;
    let owner: BareJid = format!("extensions.{TENANT}").parse().expect("owner");

    let storage =
        extension_pubsub_storage(state, &tenant_id(TENANT)).expect("the tenant's PubSub store");
    storage
        .publish_item(
            &owner,
            "urn:example:state",
            &PubSubItem::new(Some("state".to_owned()), None),
            None,
            true,
        )
        .await
        .expect("publish on the tenant's store");
    let owner = owner.to_string();
    assert_eq!(pubsub_nodes(&owned.tenant_db(TENANT), &owner).await, 1);
    assert!(
        deployment_pubsub_nodes(&owned, &owner).await.is_empty(),
        "nothing of the tenant's reaches the deployment's store"
    );

    let default =
        extension_pubsub_storage(state, &tenant_id("example.com")).expect("the default tenant's");
    assert!(Arc::ptr_eq(&default, &state.deps.protocol.pubsub_storage));
    assert!(
        extension_pubsub_storage(state, &tenant_id("gone.test")).is_none(),
        "a tenant this process does not serve has no store, not the deployment's"
    );
}

#[tokio::test]
async fn an_accounts_pep_nodes_are_listed_from_its_tenants_database() {
    let owned = TenantOwned::open(Server::hosting().await, &[TENANT]).await;
    let account = format!("rawkode@{TENANT}");
    let mut client = owned
        .server
        .client(TENANT_HOST, TENANT, "rawkode", "web")
        .await;
    let payload = Element::builder("note", "urn:example:note")
        .append("hello")
        .build();
    let published = client
        .iq(
            "set",
            &account,
            "publish",
            pubsub_publish("urn:example:note", "current", payload),
        )
        .await;
    assert_eq!(published.attr("type"), Some("result"), "{published:?}");

    let listed = client.iq("get", &account, "items", disco_items(None)).await;
    assert_eq!(
        item_jids(&listed),
        std::slice::from_ref(&account),
        "the node its tenant holds is listed: {listed:?}"
    );
    assert_eq!(pubsub_nodes(&owned.tenant_db(TENANT), &account).await, 1);
    assert!(deployment_pubsub_nodes(&owned, &account).await.is_empty());
}

#[tokio::test]
async fn a_tenants_spaces_are_listed_from_its_tenants_database() {
    let owned = TenantOwned::open(Server::hosting().await, &[TENANT]).await;
    let spaces_service = format!("spaces.{TENANT}");
    let spaces: BareJid = spaces_service.parse().expect("Spaces service");
    let storage =
        extension_pubsub_storage(&owned.server.state, &tenant_id(TENANT)).expect("tenant store");
    storage
        .get_or_create_node(&spaces, "lobby")
        .await
        .expect("the Space node");
    storage
        .update_node_config(&spaces, "lobby", &NodeConfig::spaces_public())
        .await
        .expect("the Space's configuration");
    assert!(deployment_pubsub_nodes(&owned, &spaces_service)
        .await
        .is_empty());

    let mut client = owned
        .server
        .client(TENANT_HOST, TENANT, "rawkode", "web")
        .await;
    let listed = client
        .iq("get", &spaces_service, "spaces", disco_items(None))
        .await;
    assert_eq!(item_jids(&listed), [spaces_service], "{listed:?}");
}

#[tokio::test]
async fn a_rooms_bots_are_listed_from_its_tenants_database() {
    const TENANT_B: &str = "tenantb.test";
    const ROOM: &str = "general@muc.tenantb.test";
    let state = websocket_state_with_tenant_extension_managers(
        &manifests(),
        idle_manager("example.com").await,
        vec![(
            tenant_id(TENANT_B),
            manager(Some(TENANT_B), RoomObservationScope::AllHostedRooms, 1).await,
        )],
    )
    .await;
    let _data = open_own_databases(&state, &[TENANT_B]).await;
    let tenant_db = Arc::clone(
        &state
            .deps
            .app_state
            .tenant_runtime(&tenant_id(TENANT_B))
            .expect("tenant runtime")
            .db,
    );
    let deployment_db = Arc::clone(&state.deps.app_state.db_pool);
    assert!(!Arc::ptr_eq(&tenant_db, &deployment_db));
    state
        .deps
        .protocol
        .room_registry
        .ask(CreateRoom {
            room_jid: ROOM.parse().expect("room"),
            waddle_id: "test".to_owned(),
            channel_id: "general".to_owned(),
            config: waddle_xmpp::muc::RoomConfig {
                members_only: false,
                ..Default::default()
            },
        })
        .await
        .expect("room actor");
    let bob: FullJid = format!("bob@{TENANT_B}/web").parse().expect("bob");
    let list = || async {
        let iq = waddle_ws_test_support::stanza::get(
            "room-bots",
            ROOM,
            disco_items(Some(ROOM_BOTS_NODE)),
        );
        let replies = dispatch_bound_iq(&state, &bob, iq).await;
        let reply: Element = replies
            .iter()
            .find_map(|reply| {
                reply
                    .parse::<Element>()
                    .ok()
                    .filter(|reply| reply.attr("id") == Some("room-bots"))
            })
            .expect("the listing's answer");
        item_jids(&reply)
    };

    // A row on the deployment's database is no row of the tenant's.
    record_bot_room(&deployment_db, TENANT_B, ROOM, FIXTURE).await;
    assert!(
        list().await.is_empty(),
        "the deployment's rows are not read"
    );

    record_bot_room(&tenant_db, TENANT_B, ROOM, FIXTURE).await;
    assert_eq!(list().await, [format!("{FIXTURE}@extensions.{TENANT_B}")]);
}

#[tokio::test]
async fn destroying_a_room_deletes_its_bot_rows_on_its_tenants_database_only() {
    let room = format!("lab@muc.{TENANT}");
    let owned = TenantOwned::open(Server::hosting().await, &[TENANT]).await;
    make_server_owner(&owned.server.state, &format!("admin@{TENANT}")).await;
    let mut admin = owned
        .server
        .client(TENANT_HOST, TENANT, "admin", "desk")
        .await;
    let joined = admin.join(&room, "admin").await;
    assert_eq!(joined.attr("type"), None, "{joined:?}");
    for db in [owned.tenant_db(TENANT), owned.deployment_db()] {
        record_bot_room(&db, TENANT, &room, FIXTURE).await;
    }

    let destroy = Element::builder("query", NS_MUC_OWNER)
        .append(Element::builder("destroy", NS_MUC_OWNER).build())
        .build();
    let destroyed = admin.iq("set", &room, "destroy", destroy).await;
    assert_eq!(destroyed.attr("type"), Some("result"), "{destroyed:?}");

    assert_eq!(bot_rows(&owned.tenant_db(TENANT), &room).await, 0);
    assert_eq!(
        bot_rows(&owned.deployment_db(), &room).await,
        1,
        "the deployment's database is not the room's tenant's"
    );
}
