//! The local domains the transport serves now: the domains the S2S snapshot
//! holds credentials for, narrowed to those an active tenant of the process
//! serves at the moment of the question.
//!
//! The snapshot is fixed at startup, and so are its credentials; the tenants
//! are not. A domain whose tenant a manifest reload removed is no longer
//! local: no inbound stream is accepted for it, no outbound stream is dialled
//! from it, no dialback is answered for it and no certificate is presented
//! for it. A tenant a reload adds is local as soon as the snapshot holds
//! credentials for its domain.

use std::sync::Arc;

use rustls::sign::CertifiedKey;
use waddle_xmpp::identity::CanonicalDomain;

use crate::s2s::config::S2sConfig;
use crate::s2s::route::ServedTenants;

/// The local domains of the transport, read at every use.
#[derive(Clone)]
pub(super) struct LocalDomains {
    config: Arc<S2sConfig>,
    /// The tenants serving the domains; `None` serves every domain of the
    /// snapshot, for a transport run without tenants.
    served: Option<ServedTenants>,
}

impl std::fmt::Debug for LocalDomains {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalDomains")
            .field("tenant_gated", &self.served.is_some())
            .finish_non_exhaustive()
    }
}

impl LocalDomains {
    pub(super) fn new(config: Arc<S2sConfig>, served: Option<ServedTenants>) -> Self {
        Self { config, served }
    }

    /// Whether `domain` is a local domain: one the snapshot holds
    /// credentials for and an active tenant serves now.
    pub(super) fn is_local(&self, domain: &CanonicalDomain) -> bool {
        self.config.is_local(domain) && self.served_now(domain)
    }

    /// The credentials `domain` presents, when it is local now.
    pub(super) fn credentials(&self, domain: &CanonicalDomain) -> Option<Arc<CertifiedKey>> {
        self.served_now(domain)
            .then(|| self.config.credentials(domain))
            .flatten()
    }

    /// The domain named in an error-carrying response header whose requested
    /// domain is not served: the first local domain still served.
    pub(super) fn default_domain(&self) -> Option<CanonicalDomain> {
        self.config
            .local_domains()
            .iter()
            .find(|domain| self.served_now(domain))
            .cloned()
    }

    fn served_now(&self, domain: &CanonicalDomain) -> bool {
        self.served
            .as_ref()
            .is_none_or(|served| served.serves(domain.as_domain_ref()))
    }
}
