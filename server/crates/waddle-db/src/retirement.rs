//! Canonical JID lookup keys and retired-account refusal constants shared with
//! authentication and storage crates.

use std::borrow::Cow;

use jid::{BareJid, NodePart};
use waddle_xmpp::identity::CanonicalDomain;

/// What a session creation is refused with for a retired JID, as the text of
/// a [`DatabaseError::QueryFailed`](crate::DatabaseError::QueryFailed). It
/// names no JID.
pub const RETIRED_JID_REFUSAL: &str = "the account JID is retired";

/// The lookup key of the account `name@domain`: its Nodeprep localpart at the
/// domain's canonical form.
pub fn canonical_account_jid(name: &str, domain: &str) -> Option<BareJid> {
    let node = NodePart::new(name).ok().map(Cow::into_owned)?;
    let domain = CanonicalDomain::prepare(domain).ok()?;
    Some(BareJid::from_parts(Some(&node), domain.as_domain_ref()))
}

/// The ledger's key for the account `localpart@domain`: its bare JID in the
/// identity profile's canonical form. `None` when the name has none, and
/// then no account can hold it either.
pub fn retirement_key(localpart: &str, domain: &str) -> Option<String> {
    canonical_account_jid(localpart, domain).map(|jid| jid.to_string())
}

/// The ledger's key for a bare account JID.
pub fn retirement_key_of(jid: &BareJid) -> Option<String> {
    retirement_key(jid.node()?.as_str(), jid.domain().as_str())
}
