use super::{BareJid, PubSubError, Session};

/// The account domain of `session`'s account: the domain of the tenant it
/// is an account of. `None` for a request no session made, or a session whose
/// account JID is not a bare JID: nothing falls back to the default tenant's
/// domain, since another tenant's session would then act as its account.
pub(super) fn session_domain(session: Option<&Session>) -> Option<String> {
    session
        .and_then(|session| session.user_jid.parse::<BareJid>().ok())
        .map(|account| account.domain().as_str().to_owned())
}

/// The bare JID of `session`'s account, at the domain of its own tenant.
pub(super) fn session_bare_jid(session: &Session) -> Result<BareJid, PubSubError> {
    let domain = session_domain(Some(session)).ok_or(PubSubError::InvalidJid)?;
    format!(
        "{}@{}",
        session.xmpp_localpart.to_ascii_lowercase(),
        domain.to_ascii_lowercase()
    )
    .parse::<BareJid>()
    .map_err(|_| PubSubError::InvalidJid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_an_account_of_its_own_tenant() {
        let session = Session::new("Alice@rawkode.chat", "alice", "Alice");
        assert_eq!(
            session_domain(Some(&session)).as_deref(),
            Some("rawkode.chat")
        );
        assert_eq!(
            session_bare_jid(&session).expect("bare jid").as_str(),
            "alice@rawkode.chat"
        );
    }

    #[test]
    fn no_session_has_no_domain_rather_than_the_default_tenants() {
        assert_eq!(session_domain(None), None);
        let session = Session::new("not a bare jid", "alice", "alice");
        assert_eq!(session_domain(Some(&session)), None);
        assert!(session_bare_jid(&session).is_err());
    }
}
