//! The tenant a room, an admin command or a topology seed belongs to.
//!
//! Every tenant has its own MUC service, Spaces service, channel catalog,
//! authorization store and owners. [`TenantScope`] names them for one tenant,
//! so code that acts on rooms acts on that tenant's rooms alone.

use std::sync::Arc;

use jid::{BareJid, DomainPart};

use crate::server::bootstrap_membership::BootstrapMembershipConfig;
use crate::server::tenant_routing::ResolvedTenant;
use crate::server::xmpp_channels::CatalogTenant;
use crate::server::{resolve_server_owner_jids, AppState};

/// One tenant's room services and the authorities over them.
#[derive(Debug, Clone)]
pub(crate) struct TenantScope {
    /// The tenant's channel catalog and authorization store.
    pub(crate) catalog: CatalogTenant,
    /// The tenant's MUC service, the domain of its managed rooms.
    pub(crate) muc_domain: DomainPart,
    /// The tenant's Spaces service.
    pub(crate) spaces_jid: BareJid,
    /// The tenant's configured owners, accounts of its account domain: the
    /// deployment's server owners for the default tenant, the manifest
    /// `owners` for another tenant.
    pub(crate) owners: Arc<[BareJid]>,
}

impl TenantScope {
    /// Whether `room` is at this tenant's MUC service.
    pub(crate) fn serves_room(&self, room: &BareJid) -> bool {
        room.domain().as_str() == self.muc_domain.as_str()
    }
}

impl AppState {
    /// The deployment's default tenant, with the services and owners the
    /// deployment is configured with.
    pub(crate) fn default_tenant_scope(&self) -> TenantScope {
        TenantScope {
            catalog: CatalogTenant::Default,
            muc_domain: self.muc_domain.clone(),
            spaces_jid: self.spaces_jid.clone(),
            owners: Arc::clone(&self.server_owner_jids),
        }
    }

    /// The scope of `tenant`. The default tenant's is
    /// [`Self::default_tenant_scope`]; another tenant's owners are its
    /// manifest `owners` localparts at its account domain.
    pub(crate) fn tenant_scope(&self, tenant: &ResolvedTenant) -> TenantScope {
        match self.tenant_resolver.catalog_tenant(&tenant.tenant_id) {
            CatalogTenant::Default => self.default_tenant_scope(),
            catalog => TenantScope {
                catalog,
                muc_domain: tenant.muc_domain.clone(),
                spaces_jid: tenant.spaces_jid.clone(),
                owners: resolve_server_owner_jids(
                    &BootstrapMembershipConfig::with_owners(tenant.owners.clone()),
                    tenant.xmpp_domain.as_str(),
                ),
            },
        }
    }

    /// The scope of the tenant whose accounts include `account`, or `None`
    /// when no active tenant serves its domain. A single-tenant deployment
    /// serves one tenant, the default.
    pub(crate) fn tenant_scope_for_account(&self, account: &BareJid) -> Option<TenantScope> {
        if !self.tenant_resolver.is_multi_tenant() {
            return Some(self.default_tenant_scope());
        }
        self.tenant_resolver
            .tenant_for_account_domain(account.domain().as_str())
            .map(|tenant| self.tenant_scope(&tenant))
    }

    /// The channel catalog holding the managed room `room`, or `None` when
    /// no active tenant runs its MUC service.
    pub(crate) fn catalog_tenant_for_room(&self, room: &BareJid) -> Option<CatalogTenant> {
        self.tenant_resolver
            .catalog_tenant_for_muc_domain(room.domain().as_str())
    }

    /// The channel catalog of the tenant whose Spaces service is
    /// `spaces_jid`, or `None` when no active tenant runs it.
    pub(crate) fn catalog_tenant_for_spaces_service(
        &self,
        spaces_jid: &BareJid,
    ) -> Option<CatalogTenant> {
        self.tenant_resolver
            .catalog_tenant_for_spaces_service(spaces_jid)
    }
}
