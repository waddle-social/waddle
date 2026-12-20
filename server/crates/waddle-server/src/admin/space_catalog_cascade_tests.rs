use super::{
    destroy_space_channel, get_xmpp_channel, run_create, run_delete, write_channel_parent_tuple,
    AppState, Arc, BareJid, ChannelInfo, ChannelSpaceLink, Object, ObjectType, Relation, SpaceRef,
    SpacesCreateArgs, SpacesDeleteArgs, Subject, SubjectType,
};
use crate::db::{DatabaseConfig, DatabasePool};
use crate::permissions::ListSubjects;
use crate::server::xmpp_state::{upsert_xmpp_channel, XmppChannelUpsert};
use waddle_xmpp::muc::{PinPermission, WaitingRoomLevel};

async fn fresh_state() -> AppState {
    let pool = DatabasePool::try_new(DatabaseConfig::default())
        .await
        .expect("pool");
    AppState::new(Arc::new(pool))
}

async fn space(state: &AppState, name: &str) -> SpaceRef {
    run_create(
        state,
        &state.default_tenant_scope(),
        &SpacesCreateArgs {
            name: name.to_owned(),
            description: None,
            icon_url: None,
        },
        "localhost",
    )
    .await
    .unwrap_or_else(|_| panic!("create space"))
}

async fn catalog_channel(state: &AppState) -> BareJid {
    upsert_xmpp_channel(
        state.db_pool.global_actor().clone(),
        &crate::server::xmpp_state::TenantKey::localhost(),
        &XmppChannelUpsert {
            id: "dormant".to_owned(),
            name: "Dormant forum".to_owned(),
            description: Some("Topic".to_owned()),
            channel_type: "forum".to_owned(),
            position: 7,
            is_default: false,
            pin_permission: PinPermission::Anyone,
            members_only: true,
            public_room: false,
            waiting_room: Some(WaitingRoomLevel::Everyone),
        },
    )
    .await
    .expect("catalog row");
    waddle_xmpp::managed_room_jid("dormant", state.muc_domain.as_str()).expect("room JID")
}

async fn link(state: &AppState, channel_jid: &BareJid, space: &SpaceRef) {
    state
        .channel_space_link_store
        .set(&ChannelSpaceLink {
            channel_jid: channel_jid.clone(),
            space_jid: space.space_jid.clone(),
            space_node: space.space_node.clone(),
            created_at: 0,
        })
        .await
        .expect("link");
    write_channel_parent_tuple(state, channel_jid, "dormant", &space.space_node)
        .await
        .unwrap_or_else(|_| panic!("parent tuple"));
}

fn delete_args(space: &SpaceRef) -> SpacesDeleteArgs {
    SpacesDeleteArgs {
        space_jid: space.space_jid.clone(),
        space_node: Some(space.space_node.clone()),
        confirm: "yes".to_owned(),
    }
}

#[tokio::test]
async fn cascade_removes_dormant_catalog_channel_without_a_bookmark_or_actor() {
    let state = fresh_state().await;
    let space = space(&state, "Delete").await;
    let jid = catalog_channel(&state).await;
    link(&state, &jid, &space).await;
    run_delete(
        &state,
        &state.default_tenant_scope(),
        &delete_args(&space),
        "localhost",
    )
    .await
    .unwrap_or_else(|_| panic!("cascade deletion"));
    assert!(get_xmpp_channel(
        state.db_pool.global_actor().clone(),
        &crate::server::xmpp_state::TenantKey::localhost(),
        "dormant"
    )
    .await
    .expect("catalog")
    .is_none());
    assert!(state
        .channel_space_link_store
        .get(&jid)
        .await
        .expect("link")
        .is_none());
}

#[tokio::test]
async fn failed_cascade_restores_catalog_link_bookmark_and_parent_tuple() {
    let state = fresh_state().await;
    let space = space(&state, "Keep").await;
    let jid = catalog_channel(&state).await;
    link(&state, &jid, &space).await;
    state.room_registry.kill();
    state.room_registry.wait_for_shutdown().await;
    assert!(run_delete(
        &state,
        &state.default_tenant_scope(),
        &delete_args(&space),
        "localhost"
    )
    .await
    .is_err());
    let record = get_xmpp_channel(
        state.db_pool.global_actor().clone(),
        &crate::server::xmpp_state::TenantKey::localhost(),
        "dormant",
    )
    .await
    .expect("catalog")
    .expect("restored row");
    assert_eq!(record.name, "Dormant forum");
    assert_eq!(record.description.as_deref(), Some("Topic"));
    assert_eq!(record.position, 7);
    assert_eq!(record.channel_type, "forum");
    assert_eq!(record.pin_permission, PinPermission::Anyone);
    assert!(record.members_only);
    assert!(!record.public_room);
    assert_eq!(record.waiting_room, WaitingRoomLevel::Everyone);
    assert_eq!(
        state
            .channel_space_link_store
            .get(&jid)
            .await
            .expect("link")
            .expect("restored link")
            .space_node,
        space.space_node
    );
    let items = state
        .pubsub_storage
        .get_items(&state.spaces_jid, &space.space_node, None, &[])
        .await
        .expect("bookmarks");
    assert!(items.iter().any(|item| item.id == jid.to_string()));
    let parents = state
        .permission_actor
        .ask(ListSubjects {
            object: Object::new(ObjectType::Channel, "dormant"),
            relation: Relation::new("parent"),
        })
        .await
        .expect("parents");
    assert!(parents.contains(&Subject::userset(
        SubjectType::Space,
        space.space_node.as_str(),
        ""
    )));
}

#[tokio::test]
async fn external_bookmark_destruction_preserves_same_named_local_catalog_channel() {
    let state = fresh_state().await;
    catalog_channel(&state).await;
    destroy_space_channel(
        &state,
        super::SpaceService::of(
            &state
                .tenant_runtime_for_scope(&state.default_tenant_scope())
                .expect("default tenant runtime"),
            &state.default_tenant_scope(),
            "localhost",
        ),
        &"dormant@remote.example".parse().expect("remote room"),
    )
    .await
    .unwrap_or_else(|_| panic!("remove external target"));
    assert!(get_xmpp_channel(
        state.db_pool.global_actor().clone(),
        &crate::server::xmpp_state::TenantKey::localhost(),
        "dormant"
    )
    .await
    .expect("catalog")
    .is_some());
}

#[tokio::test]
async fn old_space_bookmark_does_not_destroy_channel_linked_to_another_space() {
    let state = fresh_state().await;
    let old_space = space(&state, "Old").await;
    let current_space = space(&state, "Current").await;
    let jid = catalog_channel(&state).await;
    link(&state, &jid, &current_space).await;
    let item = waddle_xmpp::xep::build_channel_item(
        &ChannelInfo {
            id: "dormant".to_owned(),
            name: "Dormant forum".to_owned(),
            channel_type: "forum".to_owned(),
        },
        state.muc_domain.as_str(),
    )
    .expect("bookmark");
    state
        .pubsub_storage
        .publish_item(&state.spaces_jid, &old_space.space_node, &item, None, false)
        .await
        .expect("old bookmark");
    run_delete(
        &state,
        &state.default_tenant_scope(),
        &delete_args(&old_space),
        "localhost",
    )
    .await
    .unwrap_or_else(|_| panic!("old space deletion"));
    assert!(get_xmpp_channel(
        state.db_pool.global_actor().clone(),
        &crate::server::xmpp_state::TenantKey::localhost(),
        "dormant"
    )
    .await
    .expect("catalog")
    .is_some());
    assert_eq!(
        state
            .channel_space_link_store
            .get(&jid)
            .await
            .expect("link")
            .expect("current link")
            .space_node,
        current_space.space_node
    );
}

#[tokio::test]
async fn a_space_holding_a_declared_room_is_not_deleted() {
    let state = fresh_state().await;
    let space = space(&state, "Holds chat").await;
    let chat = waddle_xmpp::managed_room_jid("chat", state.muc_domain.as_str()).expect("room JID");
    state
        .channel_space_link_store
        .set(&ChannelSpaceLink {
            channel_jid: chat.clone(),
            space_jid: space.space_jid.clone(),
            space_node: space.space_node.clone(),
            created_at: 0,
        })
        .await
        .expect("link");
    super::write_channel_parent_tuple(&state, &chat, "chat", &space.space_node)
        .await
        .unwrap_or_else(|_| panic!("the Space is chat's parent"));
    match run_delete(
        &state,
        &state.default_tenant_scope(),
        &delete_args(&space),
        "localhost",
    )
    .await
    {
        Err(result) => match *result {
            waddle_xmpp::commands::CommandResult::Error(waddle_xmpp::XmppError::Stanza {
                condition,
                ..
            }) => assert_eq!(condition, waddle_xmpp::StanzaErrorCondition::NotAllowed),
            _ => panic!("spaces:delete of a Space holding a declared room is not-allowed"),
        },
        Ok(()) => panic!("spaces:delete of a Space holding a declared room is refused"),
    }
    assert!(state
        .channel_space_link_store
        .get(&chat)
        .await
        .expect("link")
        .is_some());
}

/// A Space item naming a room on another service, whose localpart is a
/// local channel's id, is no room of the Space: it does not take the local
/// channel's parent grant, so the local channel the Space is parent of is
/// still destroyed with it. The foreign address sorts before the local one,
/// so it is walked first.
#[tokio::test]
async fn a_room_elsewhere_with_a_local_channels_name_does_not_spare_that_channel() {
    let state = fresh_state().await;
    let space = space(&state, "Mixed").await;
    let jid = catalog_channel(&state).await;
    link(&state, &jid, &space).await;
    let foreign = waddle_xmpp::xep::build_channel_item(
        &ChannelInfo {
            id: "dormant".to_owned(),
            name: "Dormant elsewhere".to_owned(),
            channel_type: "text".to_owned(),
        },
        "aaa.example",
    )
    .expect("foreign bookmark");
    assert!(foreign
        .id
        .as_deref()
        .is_some_and(|id| id < jid.to_string().as_str()));
    state
        .pubsub_storage
        .publish_item(&state.spaces_jid, &space.space_node, &foreign, None, false)
        .await
        .expect("foreign item");
    run_delete(
        &state,
        &state.default_tenant_scope(),
        &delete_args(&space),
        "localhost",
    )
    .await
    .unwrap_or_else(|_| panic!("deleting a Space that names a room elsewhere"));
    assert!(get_xmpp_channel(
        state.db_pool.global_actor().clone(),
        &crate::server::xmpp_state::TenantKey::localhost(),
        "dormant"
    )
    .await
    .expect("catalog")
    .is_none());
}
