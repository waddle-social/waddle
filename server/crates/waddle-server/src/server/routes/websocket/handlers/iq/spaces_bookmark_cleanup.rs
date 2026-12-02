use super::permissions::{
    channel_parent_spaces, delete_channel_parent_tuple, write_channel_parent_tuple,
};
use super::{warn, BareJid, PubSubItem, WebSocketState};
use crate::server::tenant_scope::TenantKey;

/// Move a placed channel out of every Space other than `keep_node`: retract
/// its bookmark `item_id` from each of `stale_nodes`, and remove each other
/// Space as the channel's parent, including a Space that is its parent
/// without listing a bookmark of it. Returns the Spaces a bookmark was
/// retracted from, whose subscribers the caller notifies once the move
/// stands. On a failure everything removed so far is restored and the
/// error is returned.
pub(super) async fn cleanup_stale_space_bookmarks(
    state: &WebSocketState,
    catalog: &TenantKey,
    spaces_jid: &BareJid,
    channel_id: &str,
    keep_node: &str,
    item_id: &str,
    stale_nodes: &[String],
) -> Result<Vec<String>, String> {
    let mut retracted_from = Vec::new();
    let mut removed_stale: Vec<RemovedStaleSpaceBookmark> = Vec::new();
    for stale in stale_nodes.iter().filter(|name| name.as_str() != keep_node) {
        if state
            .deps
            .app_state
            .host_grants
            .space_enrolled_at(spaces_jid, stale)
            .await
            != Ok(false)
        {
            restore_stale_space_bookmarks(state, catalog, spaces_jid, channel_id, &removed_stale)
                .await;
            return Err("could not authorize cleanup of a prior Space bookmark".to_owned());
        }
        let item_filter = [item_id.to_string()];
        let previous_item = match crate::server::routes::websocket::handlers::tenant_stores::pubsub(
            state, spaces_jid,
        )
        .get_items(spaces_jid, stale, Some(1), &item_filter)
        .await
        {
            Ok(items) => items
                .into_iter()
                .next()
                .map(|stored| stored.to_pubsub_item()),
            Err(error) => {
                restore_stale_space_bookmarks(
                    state,
                    catalog,
                    spaces_jid,
                    channel_id,
                    &removed_stale,
                )
                .await;
                return Err(format!(
                    "pubsub read stale channel bookmark from {stale} failed: {error}"
                ));
            }
        };
        let parent_tuple_deleted =
            match delete_channel_parent_tuple(state, catalog, channel_id, stale).await {
                Ok(deleted) => deleted,
                Err(error) => {
                    restore_stale_space_bookmarks(
                        state,
                        catalog,
                        spaces_jid,
                        channel_id,
                        &removed_stale,
                    )
                    .await;
                    return Err(error);
                }
            };
        match crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, spaces_jid)
            .retract_item(spaces_jid, stale, item_id)
            .await
        {
            Ok(retracted) => {
                if retracted {
                    retracted_from.push(stale.clone());
                }
                removed_stale.push(RemovedStaleSpaceBookmark {
                    node: stale.clone(),
                    item: previous_item,
                    parent_tuple_deleted,
                });
                match delete_channel_parent_tuple(state, catalog, channel_id, stale).await {
                    Ok(deleted) => {
                        if deleted {
                            if let Some(removed) = removed_stale.last_mut() {
                                removed.parent_tuple_deleted = true;
                            }
                        }
                    }
                    Err(error) => {
                        restore_stale_space_bookmarks(
                            state,
                            catalog,
                            spaces_jid,
                            channel_id,
                            &removed_stale,
                        )
                        .await;
                        return Err(error);
                    }
                }
            }
            Err(error) => {
                if parent_tuple_deleted {
                    let _ = write_channel_parent_tuple(state, catalog, channel_id, stale).await;
                }
                restore_stale_space_bookmarks(
                    state,
                    catalog,
                    spaces_jid,
                    channel_id,
                    &removed_stale,
                )
                .await;
                return Err(format!(
                    "pubsub retract stale channel bookmark from {stale} failed: {error}"
                ));
            }
        }
    }
    let parents = match channel_parent_spaces(state, catalog, channel_id).await {
        Ok(parents) => parents,
        Err(error) => {
            restore_stale_space_bookmarks(state, catalog, spaces_jid, channel_id, &removed_stale)
                .await;
            return Err(error);
        }
    };
    for parent in parents.iter().filter(|parent| parent.as_str() != keep_node) {
        if state
            .deps
            .app_state
            .host_grants
            .space_enrolled_at(spaces_jid, parent)
            .await
            != Ok(false)
        {
            restore_stale_space_bookmarks(state, catalog, spaces_jid, channel_id, &removed_stale)
                .await;
            return Err("could not authorize cleanup of a prior Space placement".to_owned());
        }
        match delete_channel_parent_tuple(state, catalog, channel_id, parent).await {
            Ok(true) => removed_stale.push(RemovedStaleSpaceBookmark {
                node: parent.clone(),
                item: None,
                parent_tuple_deleted: true,
            }),
            Ok(false) => {}
            Err(error) => {
                restore_stale_space_bookmarks(
                    state,
                    catalog,
                    spaces_jid,
                    channel_id,
                    &removed_stale,
                )
                .await;
                return Err(error);
            }
        }
    }
    Ok(retracted_from)
}

struct RemovedStaleSpaceBookmark {
    node: String,
    item: Option<PubSubItem>,
    parent_tuple_deleted: bool,
}

async fn restore_stale_space_bookmarks(
    state: &WebSocketState,
    catalog: &TenantKey,
    spaces_jid: &BareJid,
    channel_id: &str,
    removed_stale: &[RemovedStaleSpaceBookmark],
) {
    for removed in removed_stale.iter().rev() {
        if state
            .deps
            .app_state
            .host_grants
            .space_enrolled_at(spaces_jid, &removed.node)
            .await
            != Ok(false)
        {
            warn!(channel_id, node = %removed.node, "Stale Space bookmark rollback no longer authorized");
            continue;
        }
        let Some(item) = removed.item.as_ref() else {
            if removed.parent_tuple_deleted {
                let _ = write_channel_parent_tuple(state, catalog, channel_id, &removed.node).await;
            }
            continue;
        };
        match crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, spaces_jid)
            .publish_item(spaces_jid, &removed.node, item, None, false)
            .await
        {
            Ok(_) => {
                if removed.parent_tuple_deleted {
                    let _ =
                        write_channel_parent_tuple(state, catalog, channel_id, &removed.node).await;
                }
            }
            Err(error) => {
                warn!(
                    channel_id = %channel_id,
                    node = %removed.node,
                    error = %error,
                    "Failed to restore stale Space bookmark after cleanup rollback"
                );
            }
        }
    }
}
