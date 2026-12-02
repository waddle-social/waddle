//! Which tenant owns a domain.

use std::collections::HashMap;

use waddle_broker_core::identity::TenantId;

use super::error::MigrateError;

/// The service subdomains every tenant serves besides its account domain.
const SERVICE_PREFIXES: [&str; 6] = ["muc", "spaces", "upload", "community", "extensions", "push"];

/// The tenants of the deployment and the domains each one serves.
#[derive(Debug, Clone)]
pub struct TenantMap {
    tenants: Vec<TenantId>,
    by_domain: HashMap<String, usize>,
    default: usize,
}

/// What the operator named: tenants, the default one, and extra domains.
#[derive(Debug, Clone, Default)]
pub struct TenantMapSpec {
    pub tenants: Vec<String>,
    pub default_tenant: String,
    /// `WADDLE_MUC_DOMAIN` of the default tenant, when it overrides the
    /// derived `muc.<tenant>`.
    pub muc_domain: Option<String>,
    /// `WADDLE_SPACES_JID` domain of the default tenant, when it overrides
    /// the derived `spaces.<tenant>`.
    pub spaces_domain: Option<String>,
    /// Extra `(domain, tenant)` pairs.
    pub aliases: Vec<(String, String)>,
}

/// The domain of a JID-shaped string: the part after `@` and before `/`, or
/// the whole string before `/` when there is no `@`. Lower-cased.
pub fn domain_of(value: &str) -> Option<String> {
    let after_at = value.split_once('@').map_or(value, |(_, rest)| rest);
    let domain = after_at.split('/').next().unwrap_or("");
    if domain.is_empty() {
        None
    } else {
        Some(domain.to_ascii_lowercase())
    }
}

impl TenantMap {
    pub fn build(spec: &TenantMapSpec) -> Result<Self, MigrateError> {
        let mut tenants: Vec<TenantId> = Vec::new();
        let mut parse = |raw: &str| -> Result<usize, MigrateError> {
            let id = TenantId::parse(raw)
                .map_err(|error| MigrateError::Usage(format!("tenant {raw:?}: {error}")))?;
            if let Some(index) = tenants.iter().position(|known| *known == id) {
                return Ok(index);
            }
            tenants.push(id);
            Ok(tenants.len() - 1)
        };
        for raw in &spec.tenants {
            parse(raw)?;
        }
        let default = parse(&spec.default_tenant)?;
        let mut alias_targets = Vec::new();
        for (domain, tenant) in &spec.aliases {
            alias_targets.push((domain.to_ascii_lowercase(), parse(tenant)?));
        }
        let mut map = Self {
            tenants,
            by_domain: HashMap::new(),
            default,
        };
        for index in 0..map.tenants.len() {
            let account = map.tenants[index].as_str().to_owned();
            map.claim(&account, index)?;
            for prefix in SERVICE_PREFIXES {
                map.claim(&format!("{prefix}.{account}"), index)?;
            }
        }
        let default = map.default;
        for extra in [&spec.muc_domain, &spec.spaces_domain]
            .into_iter()
            .flatten()
        {
            map.claim(&extra.to_ascii_lowercase(), default)?;
        }
        for (domain, index) in alias_targets {
            map.claim(&domain, index)?;
        }
        Ok(map)
    }

    fn claim(&mut self, domain: &str, tenant: usize) -> Result<(), MigrateError> {
        match self.by_domain.insert(domain.to_owned(), tenant) {
            Some(previous) if previous != tenant => Err(MigrateError::Usage(format!(
                "domain {domain} is claimed by both {} and {}",
                self.tenants[previous].as_str(),
                self.tenants[tenant].as_str()
            ))),
            _ => Ok(()),
        }
    }

    pub fn tenants(&self) -> &[TenantId] {
        &self.tenants
    }

    pub fn len(&self) -> usize {
        self.tenants.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tenants.is_empty()
    }

    pub fn index_of(&self, tenant: &TenantId) -> Option<usize> {
        self.tenants.iter().position(|known| known == tenant)
    }

    /// The tenant serving the domain of `jid_like`.
    pub fn tenant_of_jid(&self, jid_like: &str) -> Option<usize> {
        self.by_domain.get(&domain_of(jid_like)?).copied()
    }

    /// The tenant serving `domain` itself.
    pub fn tenant_of_domain(&self, domain: &str) -> Option<usize> {
        self.by_domain.get(&domain.to_ascii_lowercase()).copied()
    }

    /// A tenant column read as a domain; `default` is the default tenant.
    pub fn tenant_of_scope(&self, scope: &str) -> Option<usize> {
        if scope == "default" {
            Some(self.default)
        } else {
            self.tenant_of_domain(scope)
        }
    }
}
