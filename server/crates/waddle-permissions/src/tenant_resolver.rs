//! Tenant routing seam for permission lookups, privileged issuance, and host-grant scoping.

use std::collections::BTreeSet;

use jid::{BareJid, DomainPart};
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::identity::CanonicalDomain;

/// The trusted homes of one tenant, as its manifest decides them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TenantTrustedHomes {
    /// The tenant has a manifest: these are its trusted homes, and the S2S
    /// snapshot's list is not read for it. An empty set trusts no remote
    /// home.
    Listed(BTreeSet<CanonicalDomain>),
    /// The tenant is served without a manifest (the default tenant of a
    /// server started without `WADDLE_TENANTS_DIR`): the S2S snapshot's
    /// `admission.trusted_homes` is its list.
    Snapshot,
    /// No active tenant has the account domain: nothing is trusted for it.
    NoTenant,
}

/// Service domains of one active tenant required by host-grant scope placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionTenantDomains {
    pub muc_domain: DomainPart,
    pub spaces_jid: BareJid,
}

/// Narrow tenant lookup contract provided by the server runtime's tenant resolver.
pub trait PermissionTenantResolver: Send + Sync {
    fn is_multi_tenant(&self) -> bool;

    fn tenant_id_for_jid(&self, jid: &BareJid) -> Option<TenantId>;

    /// Only returns true in multi-tenant mode when `domain` is an active tenant's account domain.
    /// Must return `false` in single-tenant mode so remote domains are never treated as locally served.
    fn serves_multi_tenant_account_domain(&self, domain: &str) -> bool;

    fn fallback_tenant_id(&self) -> TenantId;

    fn active_tenant_domains(&self, tenant: &TenantId) -> Option<PermissionTenantDomains>;
}
