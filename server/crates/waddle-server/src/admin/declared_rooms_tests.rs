//! A tenant has exactly the rooms its configuration declares, and an admin
//! command neither deletes nor reconfigures them; rooms an admin created
//! stay the admin's.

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
