//! XEP-0198 stream-management state on the database of the account's
//! tenant (ADR-0022).
//!
//! A stream's durable session (`sm_durable_sessions`, `sm_durable_operations`,
//! its `sm_sessions` resource snapshot and `sm_unacked` frames) and the
//! account resource bindings that reference it (`account_resource_bindings`,
//! `account_resource_operations`) are on the database of the tenant that owns
//! the stream's account. The default tenant keeps the deployment's selected
//! authority; a tenant with its own services has its own
//! ([`TenantServices::durable_sm`](crate::server::tenant_services::TenantServices),
//! `account_bindings`); a served tenant with no runtime has none, so nothing
//! of its accounts reaches another tenant's database.
//!
//! A connection's account is of the tenant the connection is pinned to, so
//! the authority of a connection's stream is resolved from its account. A
//! resume names only a stream id: asked of the connection's tenant, the
//! stream of another tenant is not found.

use std::sync::{Arc, Weak};

use jid::BareJid;
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::stream_management::{
    DurableDetachedAdmission, DurableDetachedFrame, DurableDetachedResource,
    DurableDetachedSessions, InMemorySmSessionRegistry, SmRegistryError,
};

use crate::account_bindings::{
    AccountBindingStore, AccountBindingStoreError, AccountBindingStores,
    DatabaseAccountBindingStore,
};
use crate::server::state::AppState;
use crate::server::tenant_services::TenantServices;
use crate::sm_authority::{DurableDetachedRecipients, DurableSmStore};
use crate::sm_persistence::DatabaseSmPersistence;

/// Where the stream-management state of an account's tenant is.
enum SmHome {
    /// The deployment's own: the default tenant, or a tenant that shares the
    /// deployment's services.
    Deployment,
    /// The tenant's own database.
    Tenant(Arc<TenantServices>),
    /// A served tenant with no runtime, or an account at no active tenant (a
    /// tenant a reload removed, whose pinned connections may still close):
    /// nowhere.
    Unavailable,
}

impl AppState {
    fn default_tenant_id(&self) -> TenantId {
        self.tenant_resolver.fallback_tenant().tenant_id
    }

    fn sm_home_of_tenant(&self, tenant_id: &TenantId) -> SmHome {
        if *tenant_id == self.default_tenant_id() {
            return SmHome::Deployment;
        }
        match self.tenant_runtime(tenant_id) {
            Some(runtime) => runtime
                .own_services()
                .map_or(SmHome::Deployment, |services| {
                    SmHome::Tenant(Arc::clone(services))
                }),
            None => SmHome::Unavailable,
        }
    }

    fn sm_home_of_account(&self, account: &BareJid) -> SmHome {
        match self
            .tenant_resolver
            .tenant_for_account_domain(account.domain().as_str())
        {
            Some(tenant) => self.sm_home_of_tenant(&tenant.tenant_id),
            // A single-tenant server answers every domain with the default
            // tenant, and a multi-tenant one answers the default tenant's
            // domain before its routing table, so this is an account of no
            // active tenant: its state is on no database of this process.
            None => SmHome::Unavailable,
        }
    }

    /// The durable XEP-0198 session authority of the tenant that owns
    /// `account`: where the streams of `account` keep their sessions.
    /// `None` when startup selected no authority, or for an account of a
    /// served tenant with no runtime.
    pub(crate) fn durable_sm_for_account(&self, account: &BareJid) -> Option<Arc<DurableSmStore>> {
        let deployment = self.durable_sm()?;
        match self.sm_home_of_account(account) {
            SmHome::Deployment => Some(Arc::clone(deployment)),
            SmHome::Tenant(services) => Some(Arc::clone(&services.durable_sm)),
            SmHome::Unavailable => None,
        }
    }

    /// The tenants whose stream-management state is on a database of their
    /// own, with their services, sorted by tenant. The deployment's is not
    /// among them.
    pub(crate) fn tenants_with_own_sm(&self) -> Vec<(TenantId, Arc<TenantServices>)> {
        let default = self.default_tenant_id();
        let mut ids = self.tenant_runtimes.tenant_ids();
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        ids.into_iter()
            .filter(|id| *id != default)
            .filter_map(|id| {
                let services = Arc::clone(self.tenant_runtime(&id)?.own_services()?);
                Some((id, services))
            })
            .collect()
    }

    /// Every durable session authority: the deployment's first, under the
    /// default tenant, then each tenant's own. Empty when startup selected
    /// none. For sweeps over every stream (ADR-0022).
    pub(crate) fn served_durable_sm(&self) -> Vec<(TenantId, Arc<DurableSmStore>)> {
        let Some(deployment) = self.durable_sm() else {
            return Vec::new();
        };
        let mut out = vec![(self.default_tenant_id(), Arc::clone(deployment))];
        out.extend(
            self.tenants_with_own_sm()
                .into_iter()
                .map(|(id, services)| (id, Arc::clone(&services.durable_sm))),
        );
        out
    }

    /// The portable SM persistence of each tenant whose stream-management
    /// state is on its own database. The deployment's is the registry's.
    pub(crate) fn tenant_sm_persistence(&self) -> Vec<(TenantId, Arc<DatabaseSmPersistence>)> {
        self.tenants_with_own_sm()
            .into_iter()
            .map(|(id, services)| (id, Arc::clone(&services.sm_persistence)))
            .collect()
    }
}

/// Each account's binding rows on its tenant's database.
pub(crate) struct TenantAccountBindings {
    app: Weak<AppState>,
    deployment: Arc<DatabaseAccountBindingStore>,
}

impl TenantAccountBindings {
    pub(crate) fn new(app: &Arc<AppState>, deployment: DatabaseAccountBindingStore) -> Self {
        Self {
            app: Arc::downgrade(app),
            deployment: Arc::new(deployment),
        }
    }

    fn deployment(&self) -> Arc<dyn AccountBindingStore> {
        Arc::clone(&self.deployment) as Arc<dyn AccountBindingStore>
    }
}

impl AccountBindingStores for TenantAccountBindings {
    fn store_of(
        &self,
        account: &BareJid,
    ) -> Result<Arc<dyn AccountBindingStore>, AccountBindingStoreError> {
        let app = self
            .app
            .upgrade()
            .ok_or(AccountBindingStoreError::TenantUnavailable)?;
        match app.sm_home_of_account(account) {
            SmHome::Deployment => Ok(self.deployment()),
            SmHome::Tenant(services) => {
                Ok(Arc::clone(&services.account_bindings) as Arc<dyn AccountBindingStore>)
            }
            SmHome::Unavailable => Err(AccountBindingStoreError::TenantUnavailable),
        }
    }

    fn stores(&self) -> Vec<Arc<dyn AccountBindingStore>> {
        let mut stores = vec![self.deployment()];
        if let Some(app) = self.app.upgrade() {
            stores.extend(app.tenants_with_own_sm().into_iter().map(|(_, services)| {
                Arc::clone(&services.account_bindings) as Arc<dyn AccountBindingStore>
            }));
        }
        stores
    }
}

/// The detached durable sessions of each account, read from and admitted
/// to on its tenant's authority.
pub(crate) struct TenantDurableDetachedRecipients {
    app: Weak<AppState>,
}

impl TenantDurableDetachedRecipients {
    pub(crate) fn new(app: &Arc<AppState>) -> Self {
        Self {
            app: Arc::downgrade(app),
        }
    }

    fn recipients_of(&self, account: &BareJid) -> Option<DurableDetachedRecipients> {
        let store = self.app.upgrade()?.durable_sm_for_account(account)?;
        Some(DurableDetachedRecipients::new(DurableSmStore::clone(
            &store,
        )))
    }
}

#[async_trait::async_trait]
impl DurableDetachedSessions for TenantDurableDetachedRecipients {
    async fn detached_resources(
        &self,
        registry: &InMemorySmSessionRegistry,
        account: &BareJid,
    ) -> Result<Vec<DurableDetachedResource>, SmRegistryError> {
        match self.recipients_of(account) {
            Some(recipients) => recipients.detached_resources(registry, account).await,
            None => Ok(Vec::new()),
        }
    }

    async fn admit(
        &self,
        registry: &InMemorySmSessionRegistry,
        frame: DurableDetachedFrame<'_>,
    ) -> Result<DurableDetachedAdmission, SmRegistryError> {
        match self.recipients_of(&frame.resource.to_bare()) {
            Some(recipients) => recipients.admit(registry, frame).await,
            None => Ok(DurableDetachedAdmission::NoSession),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::server::tenancy_bootstrap::TenantManifestSpec;
    use crate::test_support::{reload_tenants, websocket_state_with_tenants};

    fn manifest(tenant_id: &str) -> TenantManifestSpec {
        serde_json::from_value(serde_json::json!({
            "tenantId": tenant_id,
            "admins": [format!("admin@{tenant_id}")],
            "hostnames": [tenant_id],
        }))
        .expect("manifest")
    }

    /// The stream-management state of an account of a tenant a reload
    /// removed is on no database of this process: its pinned connections
    /// never fall back to the deployment's.
    #[tokio::test]
    async fn an_account_of_a_removed_tenant_has_no_durable_authority() {
        let state = websocket_state_with_tenants(&[manifest("tenant-b.test")]).await;
        let app = &state.deps.app_state;
        let default_account: jid::BareJid = format!("alice@{}", state.default_tenant().domain())
            .parse()
            .expect("jid");
        let removed: jid::BareJid = "bob@tenant-b.test".parse().expect("jid");
        assert!(app.durable_sm_for_account(&default_account).is_some());

        reload_tenants(&state, &[]);
        assert!(
            app.durable_sm_for_account(&default_account).is_some(),
            "the default tenant's domain is matched before the routing table"
        );
        assert!(app.durable_sm_for_account(&removed).is_none());
        let stranger: jid::BareJid = "carol@remote.example".parse().expect("jid");
        assert!(app.durable_sm_for_account(&stranger).is_none());
    }
}
