//! Server-authoritative XEP-0172 `<nick/>` on messages from local accounts.
//!
//! Every message a local account sends through this server leaves it
//! carrying the account's identity-provider display name, whatever the
//! client put there: the copy routed to the peer, the room reflection, the
//! carbons and the archived rows are all built from the stamped message.
//! An account with no display name carries no `<nick/>`, and clients fall
//! back to its localpart. Messages from other servers never pass here and
//! keep their own nickname.

use waddle_xmpp::xep::replace_nickname;
use xmpp_parsers::message::{Message, MessageType};

use crate::server::routes::interpret::Deps;

/// Replace any client-supplied nickname on `message` with the display name
/// of `sender`'s account. Error messages carry none.
pub(super) async fn stamp_sender_display_name(
    message: &mut Message,
    sender: &jid::FullJid,
    deps: &Deps<'_>,
) {
    let name = match deps.web_socket_state {
        Some(state) if message.type_ != MessageType::Error => {
            let account = sender.to_bare();
            state
                .deps
                .app_state
                .account_display_names
                .resolve(&state.db_of(&account), &account)
                .await
        }
        _ => None,
    };
    replace_nickname(message, name.as_deref());
}
