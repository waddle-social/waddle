//! The domains the S2S router serves: those of every active tenant of the
//! process, each tenant with its own account domain and services (ADR-0021).
//!
//! The router classifies the `to` address of an inbound stanza, and accepts a
//! local resource's stanza as sent from a local account, against this set. A
//! domain that no active tenant serves is not served: it is never read as the
//! default tenant's. A tenant added or removed by a manifest reload applies to
//! the next stanza, because the set is read from the live routing table.

use std::sync::{Arc, RwLock};

use jid::{DomainPart, DomainRef, Jid};

use crate::destination::{Destination, ServedDomains, ServedService};
use crate::server::tenant_routing::{TenantHostResolver, TenantRoutingTable};

/// Where the router reads the served domains of the active tenants from.
trait ServedSource: Send + Sync {
    /// The domains of each active tenant now.
    fn tenants(&self) -> Arc<[ServedDomains]>;
}

/// The tenants of a fixed list: a process that does not reload tenants, or a
/// suite.
struct Fixed(Arc<[ServedDomains]>);

impl ServedSource for Fixed {
    fn tenants(&self) -> Arc<[ServedDomains]> {
        Arc::clone(&self.0)
    }
}

/// The active tenants of the live routing table. Rebuilt when the table is
/// replaced.
struct Live {
    resolver: Arc<TenantHostResolver>,
    cache: RwLock<Option<Cached>>,
}

struct Cached {
    /// The table `tenants` was built from; `None` for a single-tenant
    /// resolver, whose one tenant never changes.
    table: Option<Arc<TenantRoutingTable>>,
    tenants: Arc<[ServedDomains]>,
}

impl Live {
    fn build(&self) -> Arc<[ServedDomains]> {
        self.resolver
            .active_tenants()
            .iter()
            // A tenant whose domains are not canonical serves none through
            // S2S; startup refuses such a configuration.
            .filter_map(|tenant| {
                tenant
                    .service_domains()
                    .served_domains(tenant.xmpp_domain.as_str())
            })
            .collect()
    }
}

impl ServedSource for Live {
    fn tenants(&self) -> Arc<[ServedDomains]> {
        let table = if self.resolver.is_multi_tenant() {
            self.resolver.snapshot().ok()
        } else {
            None
        };
        let current = |cached: &Cached| match (&cached.table, &table) {
            (Some(built), Some(table)) => Arc::ptr_eq(built, table),
            (None, None) => true,
            _ => false,
        };
        if let Ok(guard) = self.cache.read() {
            if let Some(cached) = guard.as_ref().filter(|cached| current(cached)) {
                return Arc::clone(&cached.tenants);
            }
        }
        let tenants = self.build();
        if let Ok(mut guard) = self.cache.write() {
            *guard = Some(Cached {
                table,
                tenants: Arc::clone(&tenants),
            });
        }
        tenants
    }
}

/// The exact domains the process serves, tenant by tenant: each active
/// tenant's account domain and the domain of each of its services.
///
/// Matching is exact, as [`ServedDomains`]'s is. Cheap to clone.
#[derive(Clone)]
pub struct ServedTenants {
    source: Arc<dyn ServedSource>,
}

impl std::fmt::Debug for ServedTenants {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServedTenants")
            .field("tenants", &self.source.tenants().len())
            .finish()
    }
}

impl ServedTenants {
    /// The tenants of a fixed list, each with its served domains.
    pub fn fixed(tenants: impl IntoIterator<Item = ServedDomains>) -> Self {
        Self {
            source: Arc::new(Fixed(tenants.into_iter().collect())),
        }
    }

    /// One tenant serving `served`.
    pub fn single(served: ServedDomains) -> Self {
        Self::fixed([served])
    }

    /// The active tenants of `resolver`, read at every use: a tenant its
    /// routing table gains or loses is served, or no longer served, from
    /// the next stanza.
    pub fn of_resolver(resolver: Arc<TenantHostResolver>) -> Self {
        Self {
            source: Arc::new(Live {
                resolver,
                cache: RwLock::new(None),
            }),
        }
    }

    /// The domains of each active tenant now.
    pub fn tenants(&self) -> Arc<[ServedDomains]> {
        self.source.tenants()
    }

    /// Whether `domain` is the account domain or a service domain of some
    /// active tenant.
    pub fn serves(&self, domain: &DomainRef) -> bool {
        self.tenants().iter().any(|tenant| tenant.serves(domain))
    }

    /// Whether `domain` is a domain some active tenant withholds: one of
    /// its own service domains that names no service, such as the MUC and
    /// Spaces domains of an identity-only tenant. It is neither served nor
    /// any peer's.
    pub fn withholds(&self, domain: &DomainRef) -> bool {
        self.tenants().iter().any(|tenant| tenant.withholds(domain))
    }

    /// Whether `a` and `b` are domains of two different active tenants of
    /// this process: neighbours that reach each other as remote servers do,
    /// through the router's in-process loopback.
    pub fn co_hosted(&self, a: &DomainRef, b: &DomainRef) -> bool {
        let tenants = self.tenants();
        let at = |domain: &DomainRef| tenants.iter().position(|tenant| tenant.serves(domain));
        matches!((at(a), at(b)), (Some(x), Some(y)) if x != y)
    }

    /// Whether `domain` is the account domain of some active tenant.
    pub fn is_account_domain(&self, domain: &DomainRef) -> bool {
        self.tenants()
            .iter()
            .any(|tenant| *tenant.local() == *domain)
    }

    /// The domains of the service `service` at the tenant that serves
    /// `domain`, as its account domain or one of its services. None for a
    /// domain no tenant serves: another tenant's services are not listed
    /// to a peer that reached this one.
    pub fn services_beside(&self, domain: &DomainRef, service: ServedService) -> Vec<DomainPart> {
        self.tenants()
            .iter()
            .find(|tenant| tenant.serves(domain))
            .map(|tenant| {
                tenant
                    .domains_of(service)
                    .filter_map(|domain| domain.as_str().parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Classify the `to` address of a stanza against the tenant that serves
    /// its domain. An address at no tenant is unserved ([`Destination::Remote`]
    /// or [`Destination::Invalid`]), never an address of another tenant; an
    /// address at a domain a tenant withholds is that tenant's
    /// [`Destination::Invalid`] answer; with no tenant at all, nothing is
    /// served and [`Destination::Missing`] is the answer.
    pub fn classify(&self, to: Option<&Jid>) -> Destination {
        let tenants = self.tenants();
        let mut unserved = None;
        for tenant in tenants.iter() {
            let destination = tenant.classify(to);
            if destination.unserved().is_none() {
                return destination;
            }
            if to.is_some_and(|to| tenant.withholds(to.domain())) {
                unserved = Some(destination);
                continue;
            }
            unserved.get_or_insert(destination);
        }
        unserved.unwrap_or(Destination::Missing)
    }
}
