use super::{BareJid, PubSubError, Session};

pub(super) fn session_bare_jid(
    session: &Session,
    user_domain: &str,
) -> Result<BareJid, PubSubError> {
    format!(
        "{}@{}",
        session.xmpp_localpart.to_ascii_lowercase(),
        user_domain.to_ascii_lowercase()
    )
    .parse::<BareJid>()
    .map_err(|_| PubSubError::InvalidJid)
}

/// The account domain of `session`'s account: the domain of the tenant it
/// is an account of, or the default tenant's for a request no session made.
pub(super) fn session_domain(
    session: Option<&Session>,
    state: &crate::server::routes::websocket::WebSocketState,
) -> String {
    session
        .and_then(|session| session.user_jid.parse::<BareJid>().ok())
        .map(|account| account.domain().as_str().to_owned())
        .unwrap_or_else(|| state.default_tenant().domain().to_owned())
}
