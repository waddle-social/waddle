//! Shared fixtures of the host-grant policy suites: canonical accounts and
//! the issuance policy of a fixture deployment.

use jid::BareJid;
use waddle_server::permissions::host_grant::{GrantSubject, IssuancePolicy, ServedAccountDomains};
use waddle_xmpp::identity::CanonicalDomain;

/// The account that owns every fixture room.
pub const OWNER: &str = "owner@example.com";
/// The ingress fixture's sender, a member of every fixture room.
pub const SENDER: &str = "romeo@example.com";
/// A member of every fixture room, seated as the sender's audience.
pub const PEER: &str = "alice@example.com";

pub fn bare(jid: &str) -> BareJid {
    jid.parse().expect("bare JID")
}

pub fn subject(jid: &str) -> GrantSubject {
    GrantSubject::new(bare(jid)).expect("grant subject")
}

fn domain(name: &str) -> CanonicalDomain {
    CanonicalDomain::parse_exact(name).expect("canonical domain")
}

/// The account domains the fixture deployment serves.
pub fn served() -> ServedAccountDomains {
    ServedAccountDomains::new([domain("example.com")])
}

/// The deployment's own domains and the given trusted homes.
pub fn issuance_policy(trusted_homes: &[&str]) -> IssuancePolicy {
    IssuancePolicy::new(
        [domain("example.com")],
        [domain("muc.example.com"), domain("spaces.example.com")],
        trusted_homes.iter().map(|home| domain(home)),
    )
    .expect("issuance policy")
}
