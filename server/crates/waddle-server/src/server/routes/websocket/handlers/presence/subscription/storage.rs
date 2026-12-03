use super::{warn, BareJid, DatabaseBlockingStorage, DatabaseRosterStorage, WebSocketState};

pub(in crate::server::routes::websocket::handlers::presence) async fn roster_storage(
    state: &WebSocketState,
    account: &BareJid,
) -> Option<DatabaseRosterStorage> {
    Some(crate::server::routes::websocket::handlers::tenant_stores::roster(state, account))
}

pub(in crate::server::routes::websocket::handlers::presence) fn blocking_storage(
    state: &WebSocketState,
    account: &BareJid,
) -> DatabaseBlockingStorage {
    crate::server::routes::websocket::handlers::tenant_stores::blocking(state, account)
}

pub(in crate::server::routes::websocket::handlers::presence) async fn recipient_blocks_sender(
    state: &WebSocketState,
    recipient: &BareJid,
    sender: &BareJid,
) -> bool {
    match blocking_storage(state, recipient)
        .is_blocked(recipient, sender)
        .await
    {
        Ok(blocked) => blocked,
        Err(error) => {
            warn!(error = %error, recipient = %recipient, sender = %sender, "Failed to check blocking state");
            true
        }
    }
}
