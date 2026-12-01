//! A room an enrolled host-grant scope manages, hosted for occupants at
//! another server: the revocation fixture's deployment on PostgreSQL, one
//! replica that runs an S2S snapshot admitting `home-b.test`, and the
//! inbound MUC wiring over that replica's state.
//!
//! Suites that include this module also declare `host_grant_support`,
//! `host_grant_revocation_support` and `ingress_support`.

use jid::BareJid;

use super::host_grant_revocation_support::Deployment;
use super::s2s_inbound_muc_support::Hosted;

/// The account at `home-b.test` the cases give a membership.
pub const GUEST: &str = "guest@home-b.test";
/// Its resource.
pub const GUEST_PHONE: &str = "guest@home-b.test/phone";
/// An account at `home-b.test` the room's grants do not name.
pub const STRANGER_PHONE: &str = "mallory@home-b.test/phone";

/// The managed room's deployment and its S2S side.
pub struct Managed {
    pub deployment: Deployment,
    pub hosted: Hosted,
}

impl Managed {
    pub fn room(&self) -> BareJid {
        self.deployment.room().clone()
    }

    /// The occupant JID of `nick` in the managed room.
    pub fn occupant(&self, nick: &str) -> String {
        [self.deployment.room().as_str(), "/", nick].concat()
    }
}
