//! A tenant's community owner administers that tenant's rooms only: another
//! tenant's rooms are neither listed nor reachable by address.

use super::{
    handle_affiliations, handle_create, handle_delete, handle_list, handle_occupants, AppState,
    Arc, BareJid, CommandContext, CommandResult, ListRooms,
};
use crate::server::tenant_scope::TenantKey;
use crate::server::topology::tenant_tests::{multi_tenant_state, seed_every_tenant};
use crate::server::xmpp_state::get_xmpp_channel;
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::xep::xep0050::Command;
use waddle_xmpp::{StanzaErrorCondition, XmppError};

const DEFAULT_OWNER: &str = "owner@localhost";
const TENANT_OWNER: &str = "rawkode@rawkode.chat";

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("JID")
}

fn tenant_catalog(state: &AppState) -> TenantKey {
    let tenant = state
        .tenant_resolver
        .tenant_for_account_domain("rawkode.chat")
        .expect("active tenant");
    let key = state.tenant_resolver.tenant_key(&tenant);
    assert_eq!(
        key.tenant_id(),
        &TenantId::parse("rawkode.chat").expect("tenant id")
    );
    key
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

fn context(caller: &str, node: &str, fields: &[(&str, &str)]) -> CommandContext {
    let from: jid::Jid = format!("{caller}/admin").parse().expect("caller");
    let mut form = DataForm::new(FormType::Submit);
    for (var, value) in fields {
        form = form.add_field(Field::new(*var, FieldType::TextSingle).with_value(*value));
    }
    let mut command = Command::new(node);
    command.form = Some(form);
    CommandContext {
        from,
        authenticated_user_id: Some(caller.to_string()),
        iq: xmpp_parsers::iq::Iq::from_get("admin", xmpp_parsers::ping::Ping),
        command,
        tenant_id: None,
        placement_generation: None,
        cancel_rx: None,
        chunk_tx: None,
    }
}

fn listed_rooms(result: &CommandResult) -> Vec<String> {
    let CommandResult::CompletedPage { form, .. } = result else {
        panic!("channels:list completes with a page");
    };
    form.items
        .iter()
        .filter_map(|item| {
            item.iter()
                .find(|field| field.var.as_deref() == Some("channel_jid"))
                .and_then(|field| field.values.first().cloned())
        })
        .collect()
}

fn refused_as(result: &CommandResult, condition: StanzaErrorCondition) {
    match result {
        CommandResult::Error(XmppError::Stanza { condition: c, .. }) if *c == condition => {}
        CommandResult::Error(other) => panic!("expected {condition:?}, got {other:?}"),
        _ => panic!("expected {condition:?}, got a completed command"),
    }
}

#[tokio::test]
async fn each_tenants_owner_lists_its_own_rooms_only() {
    let state = two_tenants().await;

    let tenant_rooms = listed_rooms(
        &handle_list(
            context(TENANT_OWNER, super::NODE_LIST, &[]),
            Arc::clone(&state),
        )
        .await,
    );
    assert_eq!(tenant_rooms.len(), 3, "{tenant_rooms:?}");
    assert!(tenant_rooms
        .iter()
        .all(|room| room.ends_with("@muc.rawkode.chat")));

    let default_rooms = listed_rooms(
        &handle_list(
            context(DEFAULT_OWNER, super::NODE_LIST, &[]),
            Arc::clone(&state),
        )
        .await,
    );
    assert_eq!(default_rooms.len(), 3, "{default_rooms:?}");
    assert!(default_rooms
        .iter()
        .all(|room| room.ends_with("@muc.localhost")));

    // Both tenants' rooms are live in the one registry the listing reads.
    let live = state.room_registry.ask(ListRooms).await.expect("rooms");
    assert!(live.contains(&jid("chat@muc.rawkode.chat")));
    assert!(live.contains(&jid("chat@muc.localhost")));
}

#[tokio::test]
async fn an_owner_cannot_reach_another_tenants_rooms() {
    let state = two_tenants().await;
    let delete = |caller: &str, room: &str| {
        context(
            caller,
            super::NODE_DELETE,
            &[("channel_jid", room), ("confirm", "yes")],
        )
    };

    // The tenant's owner cannot delete, nor read the occupants or
    // affiliations of, the default tenant's chat; it is not found.
    refused_as(
        &handle_delete(
            delete(TENANT_OWNER, "chat@muc.localhost"),
            Arc::clone(&state),
        )
        .await,
        StanzaErrorCondition::ItemNotFound,
    );
    refused_as(
        &handle_occupants(
            context(
                TENANT_OWNER,
                super::NODE_OCCUPANTS,
                &[("channel_jid", "chat@muc.localhost")],
            ),
            Arc::clone(&state),
        )
        .await,
        StanzaErrorCondition::ItemNotFound,
    );
    refused_as(
        &handle_affiliations(
            context(
                TENANT_OWNER,
                super::NODE_AFFILIATIONS,
                &[("channel_jid", "chat@muc.localhost")],
            ),
            Arc::clone(&state),
        )
        .await,
        StanzaErrorCondition::ItemNotFound,
    );
    // Nor can the default tenant's owner reach the tenant's chat.
    refused_as(
        &handle_delete(
            delete(DEFAULT_OWNER, "chat@muc.rawkode.chat"),
            Arc::clone(&state),
        )
        .await,
        StanzaErrorCondition::ItemNotFound,
    );
    let actor = state.db_pool.global_actor().clone();
    for (catalog, room) in [
        (state.default_tenant_key(), "chat@muc.localhost"),
        (tenant_catalog(&state), "chat@muc.rawkode.chat"),
    ] {
        assert!(
            get_xmpp_channel(actor.clone(), &catalog, "chat")
                .await
                .expect("catalog")
                .is_some(),
            "{room} keeps its catalog row"
        );
    }

    // An account of the tenant that is not its owner administers nothing.
    refused_as(
        &handle_list(
            context("alice@rawkode.chat", super::NODE_LIST, &[]),
            Arc::clone(&state),
        )
        .await,
        StanzaErrorCondition::Forbidden,
    );
}

#[tokio::test]
async fn an_owner_creates_and_deletes_rooms_in_its_own_tenant() {
    let state = two_tenants().await;
    let created = handle_create(
        context(TENANT_OWNER, super::NODE_CREATE, &[("name", "Ops")]),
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
    let room = jid(&room);
    assert_eq!(room.domain().as_str(), "muc.rawkode.chat");
    let channel_id = room.node().expect("room localpart").to_string();
    let actor = state.db_pool.global_actor().clone();
    assert!(
        get_xmpp_channel(actor.clone(), &tenant_catalog(&state), &channel_id)
            .await
            .expect("catalog")
            .is_some()
    );
    assert!(
        get_xmpp_channel(actor.clone(), &state.default_tenant_key(), &channel_id)
            .await
            .expect("catalog")
            .is_none()
    );

    let deleted = handle_delete(
        context(
            TENANT_OWNER,
            super::NODE_DELETE,
            &[("channel_jid", room.as_str()), ("confirm", "yes")],
        ),
        Arc::clone(&state),
    )
    .await;
    assert!(
        matches!(deleted, CommandResult::Completed { .. }),
        "channels:delete completes"
    );
    assert!(
        get_xmpp_channel(actor, &tenant_catalog(&state), &channel_id)
            .await
            .expect("catalog")
            .is_none()
    );
}

/// A visitor may own a room or a Space of another tenant, and administers
/// that tenant only when its manifest names it (#3349).
#[tokio::test]
async fn owning_a_space_makes_only_the_tenants_own_accounts_administrators() {
    use crate::admin::is_tenant_community_owner;

    let state = two_tenants().await;
    let default_scope = state.default_tenant_scope();
    let tenant_scope = state
        .tenant_scope_for_account(&jid(TENANT_OWNER))
        .expect("tenant scope");
    let at_the_domain_of =
        |account: &str| jid(&format!("space-owner@{}", jid(account).domain().as_str()));
    let local = at_the_domain_of(DEFAULT_OWNER);
    let visitor = at_the_domain_of(TENANT_OWNER);
    for scope in [&default_scope, &tenant_scope] {
        let runtime = state.tenant_runtime_for_scope(scope).expect("runtime");
        runtime
            .pubsub_storage
            .get_or_create_node(&scope.spaces_jid, "general")
            .await
            .expect("Space");
        for account in [&local, &visitor] {
            runtime
                .pubsub_storage
                .set_affiliation(
                    &scope.spaces_jid,
                    "general",
                    account,
                    waddle_xmpp::pubsub::Affiliation::Owner,
                )
                .await
                .expect("Space owner");
        }
    }

    assert!(is_tenant_community_owner(&state, &default_scope, &local).await);
    assert!(!is_tenant_community_owner(&state, &default_scope, &visitor).await);
    assert!(is_tenant_community_owner(&state, &tenant_scope, &visitor).await);
    assert!(!is_tenant_community_owner(&state, &tenant_scope, &local).await);
    // Whom the manifest names administers, wherever its account lives.
    assert!(is_tenant_community_owner(&state, &tenant_scope, &jid(TENANT_OWNER)).await);
}

/// Two tenants' group DMs with the same identifier are separate objects: the
/// durable member mirror keeps each tenant's members apart, and writing or
/// removing a member in one tenant never touches the other's. The mirror is
/// exercised directly: the test permission backend keeps one tuple table for
/// every tenant, where production's stores are separate.
#[tokio::test]
async fn group_dm_member_mirrors_are_kept_per_tenant() {
    use super::{
        delete_durable_group_dm_member_tuple, has_durable_group_dm_membership,
        list_durable_group_dm_members, persist_durable_group_dm_member_tuple,
    };

    let state = two_tenants().await;
    let default_room =
        waddle_xmpp::managed_room_jid("shared-dm", state.muc_domain.as_str()).expect("room");
    let tenant_room = waddle_xmpp::managed_room_jid("shared-dm", "muc.rawkode.chat").expect("room");
    let alice = jid("alice@localhost");
    let bob = jid("bob@rawkode.chat");

    persist_durable_group_dm_member_tuple(&state, &default_room, &alice)
        .await
        .expect("default tenant member");
    persist_durable_group_dm_member_tuple(&state, &tenant_room, &bob)
        .await
        .expect("other tenant member");

    let members = |room: BareJid| {
        let state = Arc::clone(&state);
        async move {
            list_durable_group_dm_members(&state, &room)
                .await
                .unwrap_or_else(|_| panic!("member lookup"))
        }
    };
    assert_eq!(members(default_room.clone()).await, vec![alice.clone()]);
    assert_eq!(members(tenant_room.clone()).await, vec![bob.clone()]);
    assert!(!has_durable_group_dm_membership(&state, &default_room, &bob).await);
    assert!(!has_durable_group_dm_membership(&state, &tenant_room, &alice).await);

    // The same account is a member in both tenants independently.
    persist_durable_group_dm_member_tuple(&state, &tenant_room, &alice)
        .await
        .expect("same account in the other tenant");
    delete_durable_group_dm_member_tuple(&state, &default_room, &alice)
        .await
        .expect("remove from the default tenant");
    assert!(!has_durable_group_dm_membership(&state, &default_room, &alice).await);
    assert!(
        has_durable_group_dm_membership(&state, &tenant_room, &alice).await,
        "removing a member from one tenant's group DM leaves the other tenant's"
    );
    assert_eq!(members(tenant_room).await, vec![alice, bob]);
}
