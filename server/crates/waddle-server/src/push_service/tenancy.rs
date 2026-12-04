//! The first-party Push Service of each tenant this process serves
//! (ADR-0021 tenant isolation).
//!
//! Every tenant runs its own Push Service at `push.<account domain>`. An
//! account registers devices with, enables, and is notified through its own
//! tenant's Push Service only: a registration naming another tenant's Push
//! Service is neither first-party for that account nor a remote service, and
//! an account no tenant of this process serves is notified through none.
//! Lookups fail closed: an account whose tenant cannot be resolved has no
//! first-party Push Service.

use std::sync::Arc;

use jid::{BareJid, DomainPart};
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::push::types::{VapidSub, VapidSubParseError};

use crate::server::tenancy_bootstrap::TenantPushSpec;
use crate::server::tenant_routing::TenantHostResolver;

/// Where a tenant's APNs and FCM credentials come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushCredentials {
    /// The deployment's `WADDLE_APNS_*` / `WADDLE_FCM_*` environment.
    Deployment,
    /// The tenant's own manifest `push` block; `None` is a tenant with no
    /// credentials, which has no APNs or FCM delivery.
    Tenant {
        tenant_id: TenantId,
        spec: Option<TenantPushSpec>,
    },
}

/// One tenant's first-party Push Service: the account domain it serves and
/// the service's JID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTenantIdentity {
    account_domain: DomainPart,
    service: BareJid,
    credentials: PushCredentials,
}

impl PushTenantIdentity {
    /// The Push Service `service` of the tenant whose accounts live at
    /// `account_domain`.
    #[must_use]
    pub fn new(account_domain: DomainPart, service: BareJid) -> Self {
        Self {
            account_domain,
            service,
            credentials: PushCredentials::Deployment,
        }
    }

    /// This tenant's APNs and FCM credentials come from `credentials`.
    #[must_use]
    pub fn with_credentials(mut self, credentials: PushCredentials) -> Self {
        self.credentials = credentials;
        self
    }

    /// Where this tenant's APNs and FCM credentials come from.
    #[must_use]
    pub fn credentials(&self) -> &PushCredentials {
        &self.credentials
    }

    /// The tenant's XMPP account domain.
    #[must_use]
    pub fn account_domain(&self) -> &DomainPart {
        &self.account_domain
    }

    /// The tenant's first-party Push Service.
    #[must_use]
    pub fn service(&self) -> &BareJid {
        &self.service
    }

    /// Whether `account` is an account of this tenant.
    #[must_use]
    pub fn serves_account(&self, account: &BareJid) -> bool {
        account.node().is_some() && account.domain().as_str() == self.account_domain.as_str()
    }

    /// The RFC 8292 §2 VAPID `sub` claim the tenant's Web Push deliveries
    /// carry: `mailto:postmaster@<account domain>` (RFC 2142), so a relay
    /// reaches the operator of the tenant the notification is for.
    pub fn vapid_sub(&self) -> Result<VapidSub, VapidSubParseError> {
        VapidSub::default_for_domain(self.account_domain.as_str())
    }

    /// The tenant a lone `push.<account domain>` Push Service serves, or
    /// `None` when `service` is not of that form.
    fn of_lone_service(service: &BareJid) -> Option<Self> {
        if service.node().is_some() {
            return None;
        }
        let account_domain = service.domain().as_str().strip_prefix("push.")?;
        Some(Self::new(account_domain.parse().ok()?, service.clone()))
    }
}

/// The first-party Push Services of the tenants a process serves, as one
/// routing table described them.
#[derive(Debug, Clone, Default)]
pub struct PushTenantIdentities {
    tenants: Vec<PushTenantIdentity>,
}

impl PushTenantIdentities {
    /// The Push Services of `tenants`.
    #[must_use]
    pub fn new(tenants: Vec<PushTenantIdentity>) -> Self {
        Self { tenants }
    }

    /// The Push Service of the tenant `account` is an account of, or `None`
    /// when no tenant here serves it.
    #[must_use]
    pub fn for_account(&self, account: &BareJid) -> Option<&PushTenantIdentity> {
        self.tenants
            .iter()
            .find(|tenant| tenant.serves_account(account))
    }

    /// Whether `service` is the first-party Push Service of any tenant here.
    #[must_use]
    pub fn serves_service(&self, service: &BareJid) -> bool {
        self.tenants.iter().any(|tenant| tenant.service == *service)
    }

    /// Every tenant's first-party Push Service.
    pub fn services(&self) -> impl Iterator<Item = &BareJid> {
        self.tenants.iter().map(PushTenantIdentity::service)
    }
}

/// How the notification outbox tells a recipient's own first-party Push
/// Service from the services of other tenants and of other servers.
pub trait FirstPartyPushServices: Send + Sync {
    /// The first-party Push Service of the tenant `recipient` is an account
    /// of, or `None` when its tenant cannot be resolved.
    fn service_for_recipient(&self, recipient: &BareJid) -> Option<&BareJid>;

    /// Whether `service` is the first-party Push Service of any tenant of
    /// this process, so never a remote one.
    fn is_first_party_service(&self, service: &BareJid) -> bool;
}

impl FirstPartyPushServices for PushTenantIdentities {
    fn service_for_recipient(&self, recipient: &BareJid) -> Option<&BareJid> {
        self.for_account(recipient).map(PushTenantIdentity::service)
    }

    fn is_first_party_service(&self, service: &BareJid) -> bool {
        self.serves_service(service)
    }
}

/// A lone `push.<domain>` Push Service: the first-party service of the
/// accounts at `<domain>` only, as a single-tenant server runs it.
impl FirstPartyPushServices for BareJid {
    fn service_for_recipient(&self, recipient: &BareJid) -> Option<&BareJid> {
        PushTenantIdentity::of_lone_service(self)
            .filter(|tenant| tenant.serves_account(recipient))
            .map(|_| self)
    }

    fn is_first_party_service(&self, service: &BareJid) -> bool {
        self == service
    }
}

/// Where a Push Service store learns the tenants it serves now.
pub trait PushServiceDirectory: Send + Sync {
    /// The first-party Push Services of the tenants served now.
    fn identities(&self) -> PushTenantIdentities;
}

/// The tenants a Push Service store serves. Cheap to clone.
#[derive(Clone)]
pub struct PushServices(Arc<dyn PushServiceDirectory>);

impl PushServices {
    /// The tenants `directory` lists.
    #[must_use]
    pub fn new(directory: Arc<dyn PushServiceDirectory>) -> Self {
        Self(directory)
    }

    /// Every active tenant of `resolver`, as a manifest reload changes
    /// them: the default tenant as `default` describes its configured
    /// service, and each other tenant at `push.<its account domain>`.
    #[must_use]
    pub fn of_tenants(resolver: Arc<TenantHostResolver>, default: PushTenantIdentity) -> Self {
        Self(Arc::new(TenantDirectory { resolver, default }))
    }

    /// The first-party Push Services of the tenants served now.
    #[must_use]
    pub fn identities(&self) -> PushTenantIdentities {
        self.0.identities()
    }
}

/// A lone `push.<domain>` Push Service, serving the accounts at `<domain>`.
/// Any other form of service JID serves no account.
impl From<BareJid> for PushServices {
    fn from(service: BareJid) -> Self {
        let tenants = PushTenantIdentity::of_lone_service(&service)
            .into_iter()
            .collect();
        Self(Arc::new(FixedDirectory(PushTenantIdentities::new(tenants))))
    }
}

struct FixedDirectory(PushTenantIdentities);

impl PushServiceDirectory for FixedDirectory {
    fn identities(&self) -> PushTenantIdentities {
        self.0.clone()
    }
}

struct TenantDirectory {
    resolver: Arc<TenantHostResolver>,
    default: PushTenantIdentity,
}

impl PushServiceDirectory for TenantDirectory {
    fn identities(&self) -> PushTenantIdentities {
        let mut tenants = vec![self.default.clone()];
        if self.resolver.is_multi_tenant() {
            let default_tenant = self.resolver.fallback_tenant().tenant_id;
            // The default tenant keeps the deployment's credentials unless
            // its own manifest brings a `push` block.
            if let Some(spec) = self
                .resolver
                .manifest_of(&default_tenant)
                .and_then(|manifest| manifest.push)
            {
                tenants[0] = self
                    .default
                    .clone()
                    .with_credentials(PushCredentials::Tenant {
                        tenant_id: default_tenant.clone(),
                        spec: Some(spec),
                    });
            }
            for tenant in self.resolver.active_tenants() {
                if tenant.tenant_id == default_tenant
                    || tenant.xmpp_domain == self.default.account_domain
                {
                    continue;
                }
                let Ok(service) = tenant.service_domains().push.parse::<BareJid>() else {
                    continue;
                };
                let spec = self
                    .resolver
                    .manifest_of(&tenant.tenant_id)
                    .and_then(|manifest| manifest.push);
                tenants.push(
                    PushTenantIdentity::new(tenant.xmpp_domain, service).with_credentials(
                        PushCredentials::Tenant {
                            tenant_id: tenant.tenant_id,
                            spec,
                        },
                    ),
                );
            }
        }
        PushTenantIdentities::new(tenants)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jid(value: &str) -> BareJid {
        value.parse().expect("jid")
    }

    #[test]
    fn a_lone_service_serves_only_its_parent_domain() {
        let service = jid("push.example.com");
        assert_eq!(
            service.service_for_recipient(&jid("alice@example.com")),
            Some(&service)
        );
        assert_eq!(service.service_for_recipient(&jid("bob@b.example")), None);
        assert_eq!(service.service_for_recipient(&jid("example.com")), None);
        assert_eq!(
            jid("pubsub.example.com").service_for_recipient(&jid("alice@example.com")),
            None
        );
    }

    #[test]
    fn each_account_resolves_to_its_own_tenant_service() {
        let identities = PushTenantIdentities::new(vec![
            PushTenantIdentity::new("a.example".parse().expect("domain"), jid("push.a.example")),
            PushTenantIdentity::new("b.example".parse().expect("domain"), jid("push.b.example")),
        ]);
        assert_eq!(
            identities.service_for_recipient(&jid("bob@b.example")),
            Some(&jid("push.b.example"))
        );
        assert_eq!(
            identities.service_for_recipient(&jid("eve@c.example")),
            None
        );
        assert!(identities.is_first_party_service(&jid("push.a.example")));
        assert!(!identities.is_first_party_service(&jid("push.c.example")));
        assert_eq!(
            identities
                .for_account(&jid("bob@b.example"))
                .map(|tenant| tenant.vapid_sub().expect("sub").as_claim()),
            Some("mailto:postmaster@b.example".to_owned())
        );
    }
}
