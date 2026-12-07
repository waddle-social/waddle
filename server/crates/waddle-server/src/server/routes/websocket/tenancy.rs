//! The tenant each runtime path acts for (ADR-0021 tenant isolation).
//!
//! One process serves several tenants, each its own XMPP account domain with
//! its own services (`muc.`, `spaces.`, `upload.`, `push.`, `community.`,
//! `extensions.` and the call mixer). A stanza, a connection or an account
//! belongs to exactly one of them, and everything done for it is done with
//! that tenant's domains: its rooms are at its MUC service, its replies come
//! from its domain, its offline messages are stamped by it, its upload slots
//! point at its host. The process's own configured domain
//! (`WADDLE_XMPP_DOMAIN`) is only the default tenant's; a path that has no
//! connection of its own (a janitor, a recovery, a replay) finds the tenant
//! from the address it handles.
//!
//! [`TenantContext`] names one tenant's domains. [`WebSocketState`] resolves
//! the context of an address or a connection from the live routing table, so
//! a tenant added or removed by a manifest reload applies to the next
//! stanza. An address at no tenant of this process belongs to another
//! server.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use jid::{BareJid, DomainRef};
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::protocol::handlers::jingle::MIXER_LOCALPART;

use super::state::XmppServiceDomains;
use super::WebSocketState;
use crate::destination::{Destination, ServedDomains};
use crate::ingress::IngressAuthority;
use crate::s2s::route::ServedTenants;
use crate::server::tenant_routing::{ResolvedTenant, TenantRoutingTable};

/// One tenant's identity and the domains it serves: its account domain and
/// the domain of each of its services.
///
/// Cheap to clone.
#[derive(Debug, Clone)]
pub(crate) struct TenantContext {
    inner: Arc<TenantContextInner>,
}

#[derive(Debug)]
struct TenantContextInner {
    tenant: ResolvedTenant,
    services: XmppServiceDomains,
    /// `None` only when a configured domain is not canonical, which startup
    /// refuses for every served domain.
    served: Option<ServedDomains>,
}

impl TenantContext {
    /// The context of `tenant`, serving `services`.
    pub(crate) fn new(tenant: ResolvedTenant, services: XmppServiceDomains) -> Self {
        let served = services.served_domains(tenant.xmpp_domain.as_str());
        Self {
            inner: Arc::new(TenantContextInner {
                tenant,
                services,
                served,
            }),
        }
    }

    /// What the tenant's manifest allows of calls.
    pub(crate) fn calls(&self) -> &waddle_sfu::TenantCallsPolicy {
        &self.inner.tenant.calls
    }

    pub(crate) fn tenant_id(&self) -> &TenantId {
        &self.inner.tenant.tenant_id
    }

    /// The tenant's XMPP account domain.
    pub(crate) fn domain(&self) -> &str {
        self.inner.tenant.xmpp_domain.as_str()
    }

    /// The tenant's XMPP account domain, which keys its rows.
    pub(crate) fn account_domain(&self) -> &jid::DomainPart {
        &self.inner.tenant.xmpp_domain
    }

    /// The tenant's service domains.
    pub(crate) fn services(&self) -> &XmppServiceDomains {
        &self.inner.services
    }

    /// The tenant's account domain and services, as destinations classify
    /// them.
    pub(crate) fn served_domains(&self) -> Option<&ServedDomains> {
        self.inner.served.as_ref()
    }

    /// The tenant's public base URL, without a trailing slash.
    pub(crate) fn base_url(&self) -> String {
        self.inner.tenant.base_url_str()
    }

    /// Whether `domain` is this tenant's account domain or the domain of one
    /// of its services.
    pub(crate) fn serves_domain(&self, domain: &DomainRef) -> bool {
        match &self.inner.served {
            Some(served) => served.serves(domain),
            None => domain.as_str() == self.domain(),
        }
    }

    /// Whether `address` is at this tenant: its account domain or one of
    /// its services.
    pub(crate) fn serves(&self, address: &BareJid) -> bool {
        self.serves_domain(address.domain())
    }

    /// Whether `domain` is this tenant's MUC service.
    pub(crate) fn is_muc(&self, domain: &DomainRef) -> bool {
        domain.as_str() == self.inner.services.muc
    }

    /// Whether the tenant runs its MUC and Spaces services: it is not
    /// identity only.
    pub(crate) fn serves_rooms(&self) -> bool {
        self.inner.services.serves_rooms()
    }

    /// Every domain this tenant serves: its account domain and each of its
    /// services, the call mixer included. An identity-only tenant's MUC and
    /// Spaces domains are withheld, not served.
    fn domains(&self) -> Vec<String> {
        let services = &self.inner.services;
        let mut domains = vec![self.domain().to_owned()];
        if services.serves_rooms() {
            domains.extend([services.muc.clone(), services.spaces.clone()]);
        }
        domains.extend([
            services.upload.clone(),
            services.extensions.clone(),
            services.push.clone(),
            services.community.clone(),
            format!("{MIXER_LOCALPART}.{}", self.domain()),
        ]);
        domains
    }
}

/// The tenants of the live routing table, indexed by every domain they
/// serve. Rebuilt when the routing table is replaced.
#[derive(Default)]
pub(crate) struct TenantContexts {
    index: RwLock<Option<Arc<TenantIndex>>>,
}

struct TenantIndex {
    /// The routing table the index was built from; `None` when the table
    /// could not be read, which holds only the default tenant.
    table: Option<Arc<TenantRoutingTable>>,
    default: TenantContext,
    by_domain: HashMap<String, TenantContext>,
    /// The domains of every tenant of the table, as destinations classify
    /// them.
    served: ServedTenants,
}

impl TenantContexts {
    fn index(&self, state: &WebSocketState) -> Arc<TenantIndex> {
        let table = state.deps.app_state.tenant_resolver.snapshot().ok();
        let current = |index: &TenantIndex| match (&index.table, &table) {
            (Some(indexed), Some(table)) => Arc::ptr_eq(indexed, table),
            (None, None) => true,
            _ => false,
        };
        if let Ok(guard) = self.index.read() {
            if let Some(index) = guard.as_ref().filter(|index| current(index)) {
                return Arc::clone(index);
            }
        }
        let index = Arc::new(TenantIndex::build(state, table));
        if let Ok(mut guard) = self.index.write() {
            *guard = Some(Arc::clone(&index));
        }
        index
    }
}

impl TenantIndex {
    fn build(state: &WebSocketState, table: Option<Arc<TenantRoutingTable>>) -> Self {
        let resolver = &state.deps.app_state.tenant_resolver;
        let default = configured_default_tenant(state);
        let mut by_domain = HashMap::new();
        if let (true, Some(table)) = (resolver.is_multi_tenant(), table.as_ref()) {
            for tenant in table.served_tenants(&resolver.fallback_tenant()) {
                if tenant.tenant_id == *default.tenant_id() {
                    continue;
                }
                let services = tenant.service_domains();
                let context = TenantContext::new(tenant, services);
                for domain in context.domains() {
                    by_domain.entry(domain).or_insert_with(|| context.clone());
                }
            }
        }
        // The default tenant's domains are its own whatever a manifest says.
        for domain in default.domains() {
            by_domain.insert(domain, default.clone());
        }
        let mut tenants: Vec<&TenantContext> = Vec::new();
        for context in by_domain.values() {
            if !tenants
                .iter()
                .any(|seen| seen.tenant_id() == context.tenant_id())
            {
                tenants.push(context);
            }
        }
        let served = ServedTenants::fixed(
            tenants
                .into_iter()
                .filter_map(|context| context.served_domains().cloned()),
        );
        Self {
            table,
            default,
            by_domain,
            served,
        }
    }
}

/// What this process serves, as one routing table described it: the
/// domains of each of its tenants. Owned and cheap to clone, for work that
/// outlives the stanza that started it.
#[derive(Clone)]
pub(crate) struct HostedDomains {
    index: Arc<TenantIndex>,
}

impl HostedDomains {
    /// The tenant of this process `domain` is at.
    pub(crate) fn tenant_for_domain(&self, domain: &DomainRef) -> Option<&TenantContext> {
        self.index.by_domain.get(domain.as_str())
    }

    /// Whether `address` is at a domain of any tenant of this process.
    pub(crate) fn serves_jid(&self, address: &jid::Jid) -> bool {
        self.tenant_for_domain(address.domain()).is_some()
    }

    /// The domains of every tenant of this process, which tell an address
    /// of this deployment from a remote one whichever tenant a stanza is
    /// for.
    pub(crate) fn served(&self) -> &ServedTenants {
        &self.index.served
    }
}

/// The default tenant, with the services this process is configured with.
fn configured_default_tenant(state: &WebSocketState) -> TenantContext {
    let fallback = state.deps.app_state.tenant_resolver.fallback_tenant();
    let tenant = if fallback.xmpp_domain.as_str() == state.deps.auth_state.xmpp_domain {
        fallback
    } else {
        // A fixture whose resolver describes another domain than its
        // configured one: the configured domain is authoritative.
        match state.deps.auth_state.xmpp_domain.parse() {
            Ok(xmpp_domain) => ResolvedTenant {
                xmpp_domain,
                ..fallback
            },
            Err(_) => fallback,
        }
    };
    // A manifest naming the default tenant may make it identity only.
    let identity_only = state
        .deps
        .app_state
        .tenant_resolver
        .default_tenant()
        .identity_only;
    TenantContext::new(
        tenant,
        state
            .deps
            .default_services
            .clone()
            .with_identity_only(identity_only),
    )
}

impl WebSocketState {
    /// The default tenant: the tenant of `WADDLE_XMPP_DOMAIN`, the only one
    /// of a single-tenant server. Its services are the configured ones.
    pub(crate) fn default_tenant(&self) -> TenantContext {
        self.tenants.index(self).default.clone()
    }

    /// What this process serves now, owned for work that outlives a stanza.
    pub(crate) fn hosted(&self) -> HostedDomains {
        HostedDomains {
            index: self.tenants.index(self),
        }
    }

    /// The tenant of a connection: the tenant its upgrade's `Host` resolved
    /// to, pinned for its lifetime, or the default tenant on a single-tenant
    /// server.
    pub(crate) fn connection_tenant(&self, pinned: Option<&ResolvedTenant>) -> TenantContext {
        let default = self.default_tenant();
        match pinned {
            // The default tenant keeps its configured services, served at
            // the host the connection reached it by.
            Some(tenant) if tenant.tenant_id == *default.tenant_id() => {
                TenantContext::new(tenant.clone(), default.services().clone())
            }
            Some(tenant) => TenantContext::new(tenant.clone(), tenant.service_domains()),
            None => default,
        }
    }

    /// The tenant of this process whose account domain, or the domain of
    /// one of whose services, `domain` is.
    pub(crate) fn tenant_for_domain(&self, domain: &str) -> Option<TenantContext> {
        self.tenants.index(self).by_domain.get(domain).cloned()
    }

    /// The tenant of this process `address` is at.
    pub(crate) fn tenant_for_address(&self, address: &BareJid) -> Option<TenantContext> {
        self.tenant_for_domain(address.domain().as_str())
    }

    /// The tenant `address` is at, or the default tenant for an address at
    /// no tenant of this process: for a path with no connection of its own
    /// that acts on `address`.
    pub(crate) fn tenant_of(&self, address: &BareJid) -> TenantContext {
        self.tenant_for_address(address)
            .unwrap_or_else(|| self.default_tenant())
    }

    /// The runtime of `tenant`: its storage handles and services. The tenant
    /// comes from the authenticated session or an address's domain, never
    /// from request data. A tenant with no runtime (none is served for it)
    /// has none; nothing falls back to another tenant's.
    pub(crate) fn runtime_for(
        &self,
        tenant: &TenantContext,
    ) -> Option<Arc<crate::server::tenant_runtime::TenantRuntime>> {
        self.deps.app_state.tenant_runtime(tenant.tenant_id())
    }

    /// The runtime of the tenant `address` is at (the default tenant's for
    /// an address at none, like [`Self::tenant_of`]).
    pub(crate) fn runtime_of(
        &self,
        address: &BareJid,
    ) -> Option<Arc<crate::server::tenant_runtime::TenantRuntime>> {
        self.runtime_for(&self.tenant_of(address))
    }

    /// The archive of the tenant `account` is at. Until the storage switch a
    /// tenant without its own services answers with the deployment's archive,
    /// so a caller converted to this accessor behaves as before.
    pub(crate) fn mam_storage_of(
        &self,
        account: &BareJid,
    ) -> Arc<dyn waddle_xmpp::mam::MamStorage> {
        self.runtime_of(account)
            .and_then(|runtime| runtime.mam_storage())
            .unwrap_or_else(|| Arc::clone(&self.deps.protocol.mam_storage))
    }

    /// The database of the tenant `account` is at. Until the storage switch
    /// a tenant without its own services answers with the deployment's pool.
    pub(crate) fn db_of(&self, account: &BareJid) -> Arc<crate::db::DatabasePool> {
        self.runtime_of(account).map_or_else(
            || Arc::clone(&self.deps.app_state.db_pool),
            |runtime| Arc::clone(&runtime.db),
        )
    }

    /// The database holding the accounts and sign-in state of `tenant`
    /// (ADR-0022): its runtime's. The default tenant with no runtime has the
    /// deployment's; any other tenant with none has none, so a sign-in on it
    /// fails closed rather than read another tenant's accounts.
    pub(crate) fn account_db_for(
        &self,
        tenant: &TenantContext,
    ) -> Option<Arc<crate::db::DatabasePool>> {
        match self.runtime_for(tenant) {
            Some(runtime) => Some(Arc::clone(&runtime.db)),
            None if tenant.tenant_id() == self.default_tenant().tenant_id() => {
                Some(Arc::clone(&self.deps.app_state.db_pool))
            }
            None => None,
        }
    }

    /// The HTTP/OIDC and SCRAM session store of the tenant `account` is at:
    /// sessions are per tenant, on the database of the account's tenant.
    pub(crate) fn sessions_of(&self, account: &BareJid) -> crate::auth::SessionManager {
        self.deps.auth_state.sessions_on(&self.db_of(account))
    }

    /// The inbox storage of the tenant `account` is at.
    pub(crate) fn inbox_storage_of(
        &self,
        account: &BareJid,
    ) -> Arc<dyn waddle_xmpp::inbox::storage::InboxStorage> {
        self.runtime_of(account).map_or_else(
            || Arc::clone(&self.deps.protocol.inbox_storage),
            |runtime| Arc::clone(&runtime.inbox_storage),
        )
    }

    /// The XEP-0191 blocking storage of the tenant `account` is at.
    pub(crate) fn blocking_storage_of(
        &self,
        account: &BareJid,
    ) -> Arc<dyn waddle_xmpp::xep::xep0191::BlockingStorage> {
        self.runtime_of(account).map_or_else(
            || Arc::clone(&self.deps.protocol.blocking_storage),
            |runtime| runtime.blocking_storage(),
        )
    }

    /// The XEP-0160 pending-delivery storage of the tenant `account` is at.
    pub(crate) fn pending_delivery_storage_of(
        &self,
        account: &BareJid,
    ) -> Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage> {
        self.runtime_of(account)
            .and_then(|runtime| runtime.pending_delivery_storage())
            .unwrap_or_else(|| Arc::clone(&self.deps.protocol.pending_delivery_storage))
    }

    /// The ingress authority of `tenant`: the authority that commits its
    /// stanzas, fences its streams and delivers its effects, on the database
    /// its stanzas are archived in (ADR-0022). The default tenant and a
    /// tenant on the deployment's services have the deployment's; a tenant
    /// with services of its own has its own, on its database; a served
    /// tenant with no runtime has one that admits nothing, so its stanzas
    /// fail closed rather than reach another tenant's database.
    pub(crate) fn ingress_for(&self, tenant: &TenantContext) -> Arc<IngressAuthority> {
        self.tenant_ingress(tenant)
            .unwrap_or_else(|| Arc::clone(&self.deps.protocol.closed_ingress))
    }

    /// [`Self::ingress_for`], `None` for a tenant whose storage is not open.
    fn tenant_ingress(&self, tenant: &TenantContext) -> Option<Arc<IngressAuthority>> {
        let deployment = &self.deps.protocol.ingress;
        if tenant.tenant_id() == self.default_tenant().tenant_id() {
            return Some(Arc::clone(deployment));
        }
        let runtime = self.runtime_for(tenant)?;
        let Some(services) = runtime.own_services() else {
            return Some(Arc::clone(deployment));
        };
        let (authority, derived) = services.ingress_from(deployment);
        if derived {
            self.adopt_tenant_ingress(tenant.tenant_id(), &authority);
        }
        Some(authority)
    }

    /// Bring a tenant authority just derived in line with what the
    /// deployment's was given at startup that lives on its database: the
    /// tenant's extension grants and its configured room observers. What is
    /// process-wide (recovery environment, occupant-id secret, host-grant
    /// gate, observers) it already shares with the deployment's.
    fn adopt_tenant_ingress(&self, tenant_id: &TenantId, authority: &Arc<IngressAuthority>) {
        let Some(account_domain) = self
            .tenant_by_id(tenant_id)
            .map(|tenant| tenant.account_domain().clone())
        else {
            return;
        };
        let runtime = self.deps.protocol.extensions.runtime(tenant_id);
        let authority = Arc::clone(authority);
        let tenant_id = tenant_id.clone();
        tokio::spawn(async move {
            if let Err(error) = crate::server::extension_commands::startup::sync_extension_grants(
                &account_domain,
                runtime
                    .as_ref()
                    .map(|runtime| (runtime.manager().as_ref(), runtime.muc_domain())),
                authority.unit_of_work(),
            )
            .await
            {
                tracing::warn!(%tenant_id, %error, "failed to reconcile the extension grants of the tenant's ingress authority");
            }
            if let Some(runtime) = runtime.filter(|_| authority.room_observers().is_some()) {
                if let Err(error) =
                    crate::room_observation::sync_configured_observers(&authority, &runtime).await
                {
                    tracing::warn!(%tenant_id, %error, "failed to record the tenant's room observers on its ingress authority");
                }
            }
        });
    }

    /// Derive `tenant_id`'s ingress authority now, if it has services of
    /// its own: a tenant opened while the server runs starts its authority's
    /// maintenance before its first stanza.
    pub(crate) fn start_tenant_ingress(&self, tenant_id: &TenantId) {
        if let Some(tenant) = self.tenant_by_id(tenant_id) {
            let _ = self.tenant_ingress(&tenant);
        }
    }

    /// The ingress authority of the tenant `address` is at (the default
    /// tenant's for an address at none, like [`Self::tenant_of`]).
    pub(crate) fn ingress_of(&self, address: &BareJid) -> Arc<IngressAuthority> {
        self.ingress_for(&self.tenant_of(address))
    }

    /// Each served tenant's ingress authority, one entry per distinct
    /// authority: tenants still on the deployment's share one, and a tenant
    /// whose storage is not open has none. Never empty: the deployment's is
    /// first. For process-wide work over every authority, such as a
    /// retirement sweep or the shutdown drain (ADR-0022). Resolving a tenant
    /// derives its authority, so this also starts the authority (and its
    /// maintenance) of a tenant no stanza has reached yet.
    pub(crate) fn served_ingress(&self) -> Vec<(TenantId, Arc<IngressAuthority>)> {
        let mut ids = self.deps.app_state.tenant_runtimes.tenant_ids();
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        let default = self.default_tenant();
        let mut out: Vec<(TenantId, Arc<IngressAuthority>)> =
            vec![(default.tenant_id().clone(), self.ingress_for(&default))];
        for id in ids {
            let Some(tenant) = self.tenant_by_id(&id) else {
                continue;
            };
            let Some(authority) = self.tenant_ingress(&tenant) else {
                continue;
            };
            if !out.iter().any(|(_, seen)| Arc::ptr_eq(seen, &authority)) {
                out.push((id, authority));
            }
        }
        out
    }

    /// The tenant of the session bound as `session`, or the default tenant
    /// for a request no session made.
    pub(crate) fn session_tenant(&self, session: Option<&jid::FullJid>) -> TenantContext {
        match session {
            Some(session) => self.tenant_of(&session.to_bare()),
            None => self.default_tenant(),
        }
    }

    /// Where a stanza of a session of `tenant` addressed to `to` goes. The
    /// session's own tenant's domains are served; a domain of another tenant
    /// of this process is a remote one, reached through the S2S router's
    /// in-process loopback exactly as a server of another deployment is
    /// (its server domain and services are answered in-process first, by
    /// `co_hosted`). `None` when the tenant's domains are not canonical,
    /// which startup refuses.
    pub(crate) fn classify_destination(
        &self,
        tenant: &TenantContext,
        to: Option<&jid::Jid>,
    ) -> Option<Destination> {
        let destination = tenant.served_domains()?.classify(to);
        // A domain another tenant of this process withholds is no remote
        // server's: it names nothing anywhere.
        if let Destination::Remote(remote) = &destination {
            if self.hosted().served().withholds(remote.domain()) {
                return Some(Destination::Invalid {
                    address: remote.address().clone(),
                    reason: crate::destination::InvalidDestination::WithheldService,
                });
            }
        }
        Some(destination)
    }

    /// Whether `address` is at a domain of any tenant of this process.
    pub(crate) fn serves_jid(&self, address: &jid::Jid) -> bool {
        self.tenant_for_domain(address.domain().as_str()).is_some()
    }

    /// Whether `a` and `b` are accounts of two different tenants of this
    /// process. Accounts of different tenants reach one another only as
    /// remote principals, never in-process: a roster row naming one is not
    /// a local contact to deliver to (see `co_hosted`).
    pub(crate) fn at_different_tenants(&self, a: &BareJid, b: &BareJid) -> bool {
        match (self.tenant_for_address(a), self.tenant_for_address(b)) {
            (Some(a), Some(b)) => a.tenant_id() != b.tenant_id(),
            _ => false,
        }
    }

    /// Whether the address written `address` is at a domain of any tenant
    /// of this process.
    pub(crate) fn serves_jid_str(&self, address: &str) -> bool {
        address
            .parse::<jid::Jid>()
            .is_ok_and(|address| self.serves_jid(&address))
    }

    /// Whether `address` is at a domain this process serves: the account
    /// domain or a service of any of its tenants, such as an extension's
    /// bot. Any other address is an entity at another server: it holds no
    /// account, inbox or device here.
    pub(crate) fn serves(&self, address: &BareJid) -> bool {
        self.tenant_for_address(address).is_some()
    }

    /// The tenant of this process whose id is `tenant_id`.
    pub(crate) fn tenant_by_id(&self, tenant_id: &TenantId) -> Option<TenantContext> {
        let index = self.tenants.index(self);
        if index.default.tenant_id() == tenant_id {
            return Some(index.default.clone());
        }
        index
            .by_domain
            .values()
            .find(|tenant| tenant.tenant_id() == tenant_id)
            .cloned()
    }

    /// The extension runtime of `tenant`, or `None` when it has no
    /// extensions.
    pub(crate) fn extension_runtime(
        &self,
        tenant: &TenantContext,
    ) -> Option<Arc<crate::server::tenant_extensions::TenantExtensionRuntime>> {
        self.deps.protocol.extensions.runtime(tenant.tenant_id())
    }

    /// The extension manager of the default tenant's runtime.
    #[cfg(test)]
    pub(crate) fn default_extension_manager(&self) -> Arc<waddle_extensions::ExtensionManager> {
        self.deps
            .protocol
            .extensions
            .manager(self.default_tenant().tenant_id())
            .expect("the default tenant runs extensions")
    }

    /// The tenant whose account domain is `domain` and its extension
    /// runtime. `domain` is the account domain of an authenticated context
    /// (a connection's or a room's tenant), never a payload's.
    pub(crate) fn extension_runtime_for_account_domain(
        &self,
        domain: &str,
    ) -> Option<(
        TenantContext,
        Arc<crate::server::tenant_extensions::TenantExtensionRuntime>,
    )> {
        let tenant = self
            .tenant_for_domain(domain)
            .filter(|tenant| tenant.domain() == domain)?;
        let runtime = self.extension_runtime(&tenant)?;
        Some((tenant, runtime))
    }

    /// The installed extension bot `bot` addresses, as the tenant of the
    /// account `requester` sees it: a bot at that tenant's extensions
    /// service, of a plugin its runtime runs.
    pub(crate) fn installed_extension_bot(
        &self,
        requester: &BareJid,
        bot: &jid::Jid,
    ) -> Option<crate::server::extension_bot::InstalledBot> {
        let tenant = self.tenant_for_address(requester)?;
        if !tenant.services().is_extensions_address(bot) {
            return None;
        }
        let runtime = self.extension_runtime(&tenant)?;
        crate::server::extension_bot::installed_bot(tenant.services(), runtime.manager(), bot)
    }

    /// Whether `address` is on the extensions service of a tenant of this
    /// process. Nothing there accepts messages or presence subscriptions.
    pub(crate) fn is_tenant_extensions_address(&self, address: &jid::Jid) -> bool {
        self.tenant_for_domain(address.domain().as_str())
            .is_some_and(|tenant| tenant.services().is_extensions_address(address))
    }

    /// The plugin whose bot `address` is, at the extensions service of the
    /// tenant of this process it addresses.
    pub(crate) fn tenant_extension_bot(
        &self,
        address: &jid::Jid,
    ) -> Option<waddle_extensions::PluginId> {
        self.tenant_for_domain(address.domain().as_str())?
            .services()
            .extension_bot(address)
    }

    /// Whether `domain` is the account domain of a tenant of this process.
    pub(crate) fn hosts_account_domain(&self, domain: &DomainRef) -> bool {
        self.tenant_for_domain(domain.as_str())
            .is_some_and(|tenant| tenant.domain() == domain.as_str())
    }
}

/// Every tenant `app_state` hosts now, the default tenant first: the tenant
/// of `default_domain`, with the configured `default_services`. For startup
/// work that runs before the WebSocket state exists.
pub(crate) fn hosted_tenants(
    app_state: &crate::server::AppState,
    default_domain: &str,
    default_services: &XmppServiceDomains,
) -> Vec<TenantContext> {
    let resolver = &app_state.tenant_resolver;
    let fallback = resolver.fallback_tenant();
    let default_tenant = match default_domain.parse() {
        Ok(xmpp_domain) if fallback.xmpp_domain.as_str() != default_domain => ResolvedTenant {
            xmpp_domain,
            ..fallback.clone()
        },
        _ => fallback.clone(),
    };
    let mut tenants = vec![TenantContext::new(default_tenant, default_services.clone())];
    if let (true, Ok(table)) = (resolver.is_multi_tenant(), resolver.snapshot()) {
        tenants.extend(
            table
                .served_tenants(&fallback)
                .into_iter()
                .filter(|tenant| tenant.tenant_id != fallback.tenant_id)
                .map(|tenant| {
                    let services = tenant.service_domains();
                    TenantContext::new(tenant, services)
                }),
        );
    }
    tenants
}

#[cfg(test)]
mod own_services_tests {
    use std::sync::Arc;

    use jid::BareJid;

    use crate::server::tenant_services::TenantServicesFactory;

    /// A tenant given its own services is served from its own database by
    /// every per-account accessor the ingress and interpret paths read.
    #[tokio::test]
    async fn a_tenant_with_own_services_is_served_from_its_own_database() {
        let state = crate::server::routes::websocket::tests::create_test_websocket_state().await;
        let account =
            BareJid::new(&format!("alice@{}", state.default_tenant().domain())).expect("account");
        let shared_db = Arc::clone(&state.deps.app_state.db_pool);
        assert!(Arc::ptr_eq(&state.db_of(&account), &shared_db));

        let dir = tempfile::tempdir().expect("tempdir");
        let factory = TenantServicesFactory::new(dir.path());
        let tenant_id = state.default_tenant().tenant_id().clone();
        state
            .deps
            .app_state
            .open_tenant_services(&factory, &tenant_id)
            .await
            .expect("open services");

        let own = state.runtime_of(&account).expect("runtime");
        assert!(own.has_own_services());
        assert!(!Arc::ptr_eq(&state.db_of(&account), &shared_db));
        assert!(Arc::ptr_eq(&state.db_of(&account), &own.db));
        assert!(Arc::ptr_eq(
            &state.inbox_storage_of(&account),
            &own.inbox_storage
        ));
        assert!(!Arc::ptr_eq(
            &state.inbox_storage_of(&account),
            &state.deps.protocol.inbox_storage
        ));
        assert!(!Arc::ptr_eq(
            &state.pending_delivery_storage_of(&account),
            &state.deps.protocol.pending_delivery_storage
        ));
        // An address at no tenant is the default tenant's, explicitly.
        let stranger = BareJid::new("bob@elsewhere.example").expect("stranger");
        assert!(Arc::ptr_eq(&state.db_of(&stranger), &own.db));
    }

    /// The default tenant resolves the deployment's ingress authority, which
    /// is served once (ADR-0022).
    #[tokio::test]
    async fn the_default_tenant_resolves_the_deployment_ingress_authority() {
        let state = crate::server::routes::websocket::tests::create_test_websocket_state().await;
        let default = state.default_tenant();
        let account = BareJid::new(&format!("alice@{}", default.domain())).expect("account");
        let shared = &state.deps.protocol.ingress;
        assert!(Arc::ptr_eq(&state.ingress_for(&default), shared));
        assert!(Arc::ptr_eq(&state.ingress_of(&account), shared));
        let served = state.served_ingress();
        assert_eq!(served.len(), 1);
        assert_eq!(&served[0].0, default.tenant_id());
        assert!(Arc::ptr_eq(&served[0].1, shared));
    }
}

#[cfg(test)]
mod live_served_tests {
    use std::sync::Arc;

    use jid::DomainPart;
    use minidom::Element;
    use xmpp_parsers::message::Message;

    use crate::s2s::remote_content::{sanitize_message, RemoteSource, ServedAddresses};
    use crate::server::routes::websocket::test_state::{
        create_test_websocket_state_with_ingress_factory, empty_extension_manager,
        TestStateOverrides,
    };
    use crate::server::routes::websocket::WebSocketState;
    use crate::server::tenancy_bootstrap::TenantManifestSpec;
    use crate::server::topology::tenant_tests::multi_tenant_state;

    const NS_SID: &str = "urn:xmpp:sid:0";

    fn manifest(tenant_id: &str) -> TenantManifestSpec {
        serde_json::from_value(serde_json::json!({
            "tenantId": tenant_id,
            "admins": [format!("admin@{tenant_id}")],
            "hostnames": [tenant_id],
        }))
        .expect("manifest")
    }

    async fn state(manifests: &[TenantManifestSpec]) -> Arc<WebSocketState> {
        let app_state = multi_tenant_state(manifests, Vec::new()).await;
        create_test_websocket_state_with_ingress_factory(
            empty_extension_manager().await,
            TestStateOverrides {
                db_pool: Some(Arc::clone(&app_state.db_pool)),
                app_state: Some(app_state),
                ..TestStateOverrides::default()
            },
            || std::future::ready(None),
        )
        .await
    }

    /// Reload the routing table to serve exactly `manifests`.
    fn reload(state: &WebSocketState, manifests: &[TenantManifestSpec]) {
        let resolver = &state.deps.app_state.tenant_resolver;
        let table = resolver.build_table(manifests).expect("routing table");
        resolver.replace_table(table);
    }

    fn domain(text: &str) -> DomainPart {
        text.parse().expect("a domain")
    }

    /// The `by` of each `<stanza-id/>` `by` names in a remote message after
    /// the account side's sanitising.
    fn kept(state: &WebSocketState, bys: &[&str]) -> Vec<String> {
        let mut message = Message::new(None);
        for by in bys {
            message.payloads.push(
                Element::builder("stanza-id", NS_SID)
                    .attr(minidom::rxml::xml_ncname!("by").to_owned(), *by)
                    .attr(minidom::rxml::xml_ncname!("id").to_owned(), "forged")
                    .build(),
            );
        }
        let hosted = state.hosted();
        sanitize_message(
            &mut message,
            Some(hosted.served() as &dyn ServedAddresses),
            RemoteSource::Account,
        );
        message
            .payloads
            .iter()
            .filter_map(|payload| payload.attr("by").map(ToOwned::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn served_domains_follow_the_routing_table_without_a_restart() {
        let state = state(&[manifest("tenant-b.test")]).await;
        assert!(state.hosted().served().serves(&domain("tenant-b.test")));
        assert!(!state.hosted().served().serves(&domain("tenant-c.test")));

        // A tenant added at runtime is served from the next read.
        reload(
            &state,
            &[manifest("tenant-b.test"), manifest("tenant-c.test")],
        );
        assert!(state.hosted().served().serves(&domain("tenant-c.test")));
        assert!(state.hosted().served().serves(&domain("muc.tenant-c.test")));

        // A tenant removed at runtime is no longer served.
        reload(&state, &[manifest("tenant-c.test")]);
        assert!(!state.hosted().served().serves(&domain("tenant-b.test")));
        assert!(!state.hosted().served().serves(&domain("muc.tenant-b.test")));
        assert!(state.hosted().served().serves(&domain("tenant-c.test")));
    }

    #[tokio::test]
    async fn a_stanza_id_in_any_tenants_name_is_removed_and_follows_the_table() {
        let state = state(&[manifest("tenant-b.test")]).await;
        let default = state.default_tenant().domain().to_owned();
        let own = format!("alice@{default}");
        let bys = [
            own.as_str(),
            "alice@tenant-b.test",
            "room@muc.tenant-b.test",
            "alice@tenant-c.test",
            "alice@remote.example",
        ];
        // Of the domains of this process, those of every tenant are
        // stripped, whichever tenant the recipient is at; another server's
        // is left, as a routing entity leaves it (XEP-0359 §3).
        assert_eq!(
            kept(&state, &bys),
            ["alice@tenant-c.test", "alice@remote.example"]
        );

        reload(
            &state,
            &[manifest("tenant-b.test"), manifest("tenant-c.test")],
        );
        assert_eq!(kept(&state, &bys), ["alice@remote.example"]);

        // A removed tenant's name is another server's again.
        reload(&state, &[manifest("tenant-c.test")]);
        assert_eq!(
            kept(&state, &bys),
            [
                "alice@tenant-b.test",
                "room@muc.tenant-b.test",
                "alice@remote.example"
            ]
        );
    }

    #[tokio::test]
    async fn one_tenants_domains_are_not_another_tenants() {
        let state = state(&[manifest("tenant-b.test"), manifest("tenant-c.test")]).await;
        let hosted = state.hosted();
        let b = hosted
            .tenant_for_domain(&domain("muc.tenant-b.test"))
            .expect("tenant b");
        let c = hosted
            .tenant_for_domain(&domain("muc.tenant-c.test"))
            .expect("tenant c");
        assert_ne!(b.tenant_id(), c.tenant_id());
        assert!(b.serves_domain(&domain("muc.tenant-b.test")));
        assert!(!b.serves_domain(&domain("tenant-c.test")));
        assert!(!b.serves_domain(&domain("muc.tenant-c.test")));
        assert!(!c.serves_domain(&domain("tenant-b.test")));
    }
}
