//! A tenant has exactly the rooms its configuration declares, and an admin
//! command neither deletes nor reconfigures them; rooms an admin created
//! stay the admin's.
//! A tenant that declares no rooms (identity only) has none, nor Spaces.

use super::{handle_create, handle_delete, AppState, Arc, BareJid, CommandContext, CommandResult};
use crate::permissions::Permission;
use crate::server::declared_rooms::{DeclaredRoomPosting, DeclaredRooms};
use crate::server::managed_channel_policy::{
    server_policy_for_managed_channel, ManagedChannelServerPolicy,
};
use crate::server::tenant_scope::TenantKey;
use crate::server::topology::tenant_tests::{multi_tenant_state, seed_every_tenant};
use crate::server::xmpp_state::{get_xmpp_channel, list_xmpp_channels};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::xep::xep0050::Command;
use waddle_xmpp::{StanzaErrorCondition, XmppError};

const TENANT_OWNER: &str = "rawkode@rawkode.chat";

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("JID")
}

async fn tenant_declaring_rooms() -> Arc<AppState> {
    let manifest = serde_json::from_value(serde_json::json!({
        "tenantId": "rawkode.chat",
        "admins": ["rawkode@rawkode.chat"],
        "rooms": [
            { "id": "chat", "name": "Chat", "default": true },
            { "id": "news", "name": "News", "kind": "announcement" },
            { "id": "staff", "posting": "owners" }
        ]
    }))
    .expect("manifest");
    let state = multi_tenant_state(&[manifest], vec![jid("owner@localhost")]).await;
    seed_every_tenant(&state).await;
    state
}

fn tenant_catalog(state: &AppState) -> TenantKey {
    let tenant = state
        .tenant_resolver
        .tenant_for_account_domain("rawkode.chat")
        .expect("active tenant");
    state.tenant_resolver.tenant_key(&tenant)
}

async fn catalog(state: &AppState, key: &TenantKey) -> Vec<(String, String, String, bool)> {
    list_xmpp_channels(state.db_pool.global_actor().clone(), key, 100, 0)
        .await
        .expect("catalog")
        .into_iter()
        .map(|channel| {
            (
                channel.id,
                channel.name,
                channel.channel_type,
                channel.is_default,
            )
        })
        .collect()
}

fn context(node: &str, fields: &[(&str, &str)]) -> CommandContext {
    let from: jid::Jid = format!("{TENANT_OWNER}/admin").parse().expect("caller");
    let mut form = DataForm::new(FormType::Submit);
    for (var, value) in fields {
        form = form.add_field(Field::new(*var, FieldType::TextSingle).with_value(*value));
    }
    let mut command = Command::new(node);
    command.form = Some(form);
    CommandContext {
        from,
        authenticated_user_id: Some(TENANT_OWNER.to_string()),
        iq: xmpp_parsers::iq::Iq::from_get("admin", xmpp_parsers::ping::Ping),
        command,
        tenant_id: None,
        placement_generation: None,
        cancel_rx: None,
        chunk_tx: None,
    }
}

#[tokio::test]
async fn a_tenant_has_exactly_its_declared_rooms() {
    let state = tenant_declaring_rooms().await;
    let declared = catalog(&state, &tenant_catalog(&state)).await;
    let row = |id: &str, name: &str, kind: &str, default| {
        (id.to_string(), name.to_string(), kind.to_string(), default)
    };
    assert_eq!(
        declared,
        [
            row("chat", "Chat", "text", true),
            row("news", "News", "announcement", false),
            row("staff", "staff", "text", false),
        ]
    );
    // The default tenant declares none: it keeps the built-in rooms.
    let builtin: Vec<String> = catalog(&state, &state.default_tenant_key())
        .await
        .into_iter()
        .map(|(id, ..)| id)
        .collect();
    assert_eq!(builtin, ["chat", "announcements", "github-actions"]);

    // The room's tenant's declaration decides its posting policy.
    let rooms = state
        .tenant_resolver
        .declared_rooms(tenant_catalog(&state).tenant_id());
    let policy = |id: &str, permission| server_policy_for_managed_channel(&rooms, id, &permission);
    assert_eq!(
        policy("chat", Permission::SendMessage),
        ManagedChannelServerPolicy::DeploymentMembership
    );
    for owners_only in ["news", "staff"] {
        assert_eq!(
            policy(owners_only, Permission::SendMessage),
            ManagedChannelServerPolicy::DeploymentOwnerOnly
        );
        assert_eq!(
            policy(owners_only, Permission::Read),
            ManagedChannelServerPolicy::DeploymentMembership
        );
    }
    // `announcements` is not this tenant's declared room: its own grants
    // decide, as for any room an admin created.
    assert_eq!(
        policy("announcements", Permission::SendMessage),
        ManagedChannelServerPolicy::ChannelOnly
    );
    assert_eq!(
        state
            .declared_room(&jid("staff@muc.rawkode.chat"))
            .map(|room| room.posting),
        Some(DeclaredRoomPosting::Owners)
    );
    assert!(state.declared_room(&jid("staff@muc.localhost")).is_none());
    assert_eq!(
        DeclaredRooms::builtin().ids(),
        ["chat", "announcements", "github-actions"]
    );
}

#[tokio::test]
async fn an_admin_cannot_delete_a_declared_room_but_deletes_its_own() {
    let state = tenant_declaring_rooms().await;
    let deleted = handle_delete(
        context(
            super::NODE_DELETE,
            &[("channel_jid", "chat@muc.rawkode.chat"), ("confirm", "yes")],
        ),
        Arc::clone(&state),
    )
    .await;
    match &deleted {
        CommandResult::Error(XmppError::Stanza {
            condition, text, ..
        }) => {
            assert_eq!(*condition, StanzaErrorCondition::NotAllowed);
            assert_eq!(
                text.as_deref(),
                Some("This room is defined by the server configuration.")
            );
        }
        _ => panic!("a declared room's deletion is refused"),
    }
    let actor = state.db_pool.global_actor().clone();
    assert!(
        get_xmpp_channel(actor.clone(), &tenant_catalog(&state), "chat")
            .await
            .expect("catalog")
            .is_some()
    );

    let created = handle_create(
        context(super::NODE_CREATE, &[("name", "Ops")]),
        Arc::clone(&state),
    )
    .await;
    let CommandResult::Completed {
        form: Some(form), ..
    } = &created
    else {
        panic!("channels:create completes");
    };
    let room = form.value("channel_jid").expect("created room").to_string();
    let deleted = handle_delete(
        context(
            super::NODE_DELETE,
            &[("channel_jid", room.as_str()), ("confirm", "yes")],
        ),
        Arc::clone(&state),
    )
    .await;
    assert!(
        matches!(deleted, CommandResult::Completed { .. }),
        "an admin-created room is deleted"
    );
}

#[tokio::test]
async fn a_room_removed_from_the_declaration_is_kept_and_becomes_ordinary() {
    let state = tenant_declaring_rooms().await;
    let manifest = serde_json::from_value(serde_json::json!({
        "tenantId": "rawkode.chat",
        "admins": ["rawkode@rawkode.chat"],
        "rooms": [{ "id": "chat", "default": true }]
    }))
    .expect("manifest");
    let table = state
        .tenant_resolver
        .build_table(&[manifest])
        .expect("routing table");
    state.tenant_resolver.replace_table(table);
    seed_every_tenant(&state).await;

    let ids: Vec<String> = catalog(&state, &tenant_catalog(&state))
        .await
        .into_iter()
        .map(|(id, ..)| id)
        .collect();
    assert_eq!(ids, ["chat", "news", "staff"]);
    assert!(state
        .declared_room(&jid("staff@muc.rawkode.chat"))
        .is_none());
    let deleted = handle_delete(
        context(
            super::NODE_DELETE,
            &[
                ("channel_jid", "staff@muc.rawkode.chat"),
                ("confirm", "yes"),
            ],
        ),
        Arc::clone(&state),
    )
    .await;
    assert!(
        matches!(deleted, CommandResult::Completed { .. }),
        "a room no longer declared is deleted like any other"
    );
}

#[tokio::test]
async fn an_admin_cannot_reconfigure_a_declared_room() {
    // A single-tenant deployment declares the built-in rooms.
    let websocket_state =
        crate::server::routes::websocket::tests::create_test_websocket_state().await;
    let state = websocket_state.deps.app_state.as_ref();
    let channel_jid =
        waddle_xmpp::managed_room_jid("chat", state.muc_domain.as_str()).expect("room");
    let refused = super::run_update(
        state,
        &state.default_tenant_scope(),
        websocket_state.as_ref(),
        &waddle_xmpp::registry::ConnectionRegistry::new(),
        &super::ChannelsUpdateArgs {
            channel_jid,
            name: Some("Lounge".to_owned()),
            topic: None,
            channel_type: None,
            is_public: None,
            members_only: None,
            password: Default::default(),
        },
        None,
    )
    .await;
    match refused {
        Err(result) => match *result {
            CommandResult::Error(XmppError::Stanza {
                condition, text, ..
            }) => {
                assert_eq!(condition, StanzaErrorCondition::NotAllowed);
                assert_eq!(
                    text.as_deref(),
                    Some("This room is defined by the server configuration.")
                );
            }
            _ => panic!("channels:update of a declared room is refused with not-allowed"),
        },
        Ok(_) => panic!("channels:update of a declared room is refused"),
    }
}

fn replace_manifests(state: &AppState, manifests: serde_json::Value) {
    let manifests: Vec<crate::server::tenancy_bootstrap::TenantManifestSpec> =
        serde_json::from_value(manifests).expect("manifests");
    let table = state
        .tenant_resolver
        .build_table(&manifests)
        .expect("routing table");
    state.tenant_resolver.replace_table(table);
}

fn spaces_service(state: &AppState, account_domain: &str) -> BareJid {
    state
        .tenant_resolver
        .tenant_for_account_domain(account_domain)
        .expect("active tenant")
        .spaces_jid
}

async fn space_nodes(state: &AppState, spaces_jid: &BareJid) -> Vec<String> {
    let mut nodes = state
        .pubsub_storage
        .list_nodes(spaces_jid)
        .await
        .expect("Spaces nodes");
    nodes.sort();
    nodes
}

#[tokio::test]
async fn a_tenant_that_becomes_identity_only_loses_its_rooms_and_spaces() {
    let rooms = serde_json::json!([
        { "id": "chat", "name": "Chat", "default": true },
        { "id": "announcements", "kind": "announcement" }
    ]);
    let manifest = |rooms: &serde_json::Value| {
        serde_json::json!([
            {
                "tenantId": "rawkode.chat",
                "admins": ["rawkode@rawkode.chat"],
                "rooms": rooms
            },
            {
                "tenantId": "other.chat",
                "admins": ["owner@other.chat"],
                "rooms": [{ "id": "lobby", "default": true }]
            }
        ])
    };
    let manifests: Vec<crate::server::tenancy_bootstrap::TenantManifestSpec> =
        serde_json::from_value(manifest(&rooms)).expect("manifests");
    let state = multi_tenant_state(&manifests, vec![jid("owner@localhost")]).await;
    seed_every_tenant(&state).await;

    // An admin-created room, another Space and an account's group DM.
    let created = handle_create(
        context(super::NODE_CREATE, &[("name", "Ops")]),
        Arc::clone(&state),
    )
    .await;
    assert!(
        matches!(created, CommandResult::Completed { .. }),
        "channels:create completes"
    );
    let key = tenant_catalog(&state);
    super::upsert_group_dm_catalog(
        &state,
        &key,
        "pals",
        &waddle_xmpp::muc::RoomConfig {
            name: "Pals".to_string(),
            group_dm: true,
            ..Default::default()
        },
    )
    .await
    .unwrap_or_else(|_| panic!("group DM catalog row"));
    let spaces = spaces_service(&state, "rawkode.chat");
    state
        .pubsub_storage
        .get_or_create_node(&spaces, "team")
        .await
        .expect("a second Space");
    assert_eq!(catalog(&state, &key).await.len(), 4);
    assert_eq!(space_nodes(&state, &spaces).await, ["general", "team"]);

    let other_key = {
        let tenant = state
            .tenant_resolver
            .tenant_for_account_domain("other.chat")
            .expect("active tenant");
        state.tenant_resolver.tenant_key(&tenant)
    };
    let other_spaces = spaces_service(&state, "other.chat");
    let other_catalog = catalog(&state, &other_key).await;
    let default_catalog = catalog(&state, &state.default_tenant_key()).await;
    let default_spaces = space_nodes(&state, &state.spaces_jid).await;

    // The tenant now declares no rooms: it is identity only.
    replace_manifests(&state, manifest(&serde_json::json!([])));
    for _ in 0..2 {
        // The second seed finds nothing left to remove.
        seed_every_tenant(&state).await;
        let left: Vec<(String, String)> =
            list_xmpp_channels(state.db_pool.global_actor().clone(), &key, 100, 0)
                .await
                .expect("catalog")
                .into_iter()
                .map(|channel| (channel.id, channel.channel_type))
                .collect();
        assert_eq!(
            left,
            [(
                "pals".to_string(),
                waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM.to_string()
            )],
            "only the account's group DM is left"
        );
        assert!(
            space_nodes(&state, &spaces).await.is_empty(),
            "the identity-only tenant has no Space, General included"
        );
        // A tenant that declares rooms, and the default tenant with the
        // built-in rooms, are untouched.
        assert_eq!(catalog(&state, &other_key).await, other_catalog);
        assert_eq!(space_nodes(&state, &other_spaces).await, ["general"]);
        assert_eq!(
            catalog(&state, &state.default_tenant_key()).await,
            default_catalog
        );
        assert_eq!(space_nodes(&state, &state.spaces_jid).await, default_spaces);
    }
}

/// The ids of an account's XEP-0402 bookmarks.
async fn bookmark_ids(state: &AppState, account: &BareJid) -> Vec<String> {
    let mut ids: Vec<String> = state
        .pubsub_storage
        .get_items(account, waddle_xmpp::xep::xep0402::NS_BOOKMARKS2, None, &[])
        .await
        .expect("bookmarks")
        .into_iter()
        .map(|item| item.id)
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn an_identity_only_tenants_bookmarks_of_its_own_rooms_are_retracted() {
    use waddle_xmpp::xep::xep0402::{build_bookmark_element, Bookmark, NS_BOOKMARKS2};

    let manifests: Vec<crate::server::tenancy_bootstrap::TenantManifestSpec> =
        serde_json::from_value(serde_json::json!([
            { "tenantId": "rawkode.chat", "admins": ["rawkode@rawkode.chat"], "rooms": [] },
            {
                "tenantId": "other.chat",
                "admins": ["owner@other.chat"],
                "rooms": [{ "id": "lobby", "default": true }]
            }
        ]))
        .expect("manifests");
    let state = multi_tenant_state(&manifests, vec![jid("owner@localhost")]).await;
    let accounts = crate::auth::NativeUserStore::new(state.db_pool.global_actor().clone());
    for (username, domain) in [("rawkode", "rawkode.chat"), ("guest", "other.chat")] {
        accounts
            .register(crate::auth::RegisterRequest {
                username: username.to_string(),
                domain: domain.to_string(),
                password: "correct horse battery staple".to_string(),
                email: None,
            })
            .await
            .expect("account");
    }
    let bookmarks = [
        "announcements@muc.rawkode.chat",
        "chat@muc.rawkode.chat",
        "lobby@muc.other.chat",
        "room@conference.remote.example",
    ];
    let identity = jid("rawkode@rawkode.chat");
    let guest = jid("guest@other.chat");
    for account in [&identity, &guest] {
        state
            .pubsub_storage
            .get_or_create_node(account, NS_BOOKMARKS2)
            .await
            .expect("bookmarks node");
        for room in bookmarks {
            let item = waddle_xmpp::pubsub::PubSubItem {
                id: Some(room.to_string()),
                publisher: Some(account.clone()),
                payload: Some(build_bookmark_element(
                    &Bookmark::new(jid(room)).with_autojoin(true),
                )),
            };
            state
                .pubsub_storage
                .publish_item(account, NS_BOOKMARKS2, &item, Some(account), false)
                .await
                .expect("bookmark");
        }
    }

    for _ in 0..2 {
        seed_every_tenant(&state).await;
        // Only the bookmarks of the identity-only tenant's own rooms go;
        // any other domain's room stays bookmarked.
        assert_eq!(
            bookmark_ids(&state, &identity).await,
            ["lobby@muc.other.chat", "room@conference.remote.example"]
        );
        // Another tenant's account keeps every bookmark it has.
        assert_eq!(bookmark_ids(&state, &guest).await, bookmarks);
    }
}

#[tokio::test]
async fn an_identity_only_tenant_started_with_rooms_in_its_catalog_loses_them() {
    let manifests: Vec<crate::server::tenancy_bootstrap::TenantManifestSpec> =
        serde_json::from_value(serde_json::json!([
            { "tenantId": "rawkode.chat", "admins": ["rawkode@rawkode.chat"], "rooms": [] }
        ]))
        .expect("manifests");
    let state = multi_tenant_state(&manifests, vec![jid("owner@localhost")]).await;
    let key = {
        let tenant = state
            .tenant_resolver
            .tenant_for_account_domain("rawkode.chat")
            .expect("active tenant");
        state.tenant_resolver.tenant_key(&tenant)
    };
    for (position, id) in ["chat", "announcements"].into_iter().enumerate() {
        crate::server::xmpp_state::upsert_xmpp_channel(
            state.db_pool.global_actor().clone(),
            &key,
            &crate::server::xmpp_state::XmppChannelUpsert {
                id: id.to_string(),
                name: id.to_string(),
                description: None,
                channel_type: "text".to_string(),
                position: position as i32,
                is_default: position == 0,
                pin_permission: Default::default(),
                members_only: false,
                public_room: true,
                waiting_room: None,
            },
        )
        .await
        .expect("catalog row");
    }
    assert_eq!(catalog(&state, &key).await.len(), 2);
    seed_every_tenant(&state).await;
    assert!(
        catalog(&state, &key).await.is_empty(),
        "the rooms a tenant held before it became identity only are removed at startup"
    );
}
