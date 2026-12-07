//! The allowance of remote profile reads per served domain (ADR-0020 D7;
//! `server/docs/planning/s2s-account-traffic-2047.md`, "Rate limit on profile
//! reads").
//!
//! A remote server may read a local account's vCard, vCard4 and nick from
//! the account's bare JID. Each remote domain has a token bucket per served
//! domain (a virtual host), and each served domain has a global bucket over
//! all its remote domains. The values here are the operator's, set in the
//! `[profile_requests]` table and overridden for one served domain by an
//! entry of `[[profile_requests.servers]]`; an entry names only the values
//! it changes and inherits the rest from the table. Unlike the connection
//! manager's limits ([`super::ResourceLimits`]) they have no low ceiling:
//! the right values depend on how many local accounts a remote domain can
//! see, so the planning note tabulates them for ~10, ~1,000 and ~10,000
//! users, and the loader only refuses values that cannot work (zero, or
//! above [`MAX_REQUESTS_PER_MINUTE`]).

use std::collections::{BTreeMap, BTreeSet};

use waddle_xmpp::identity::CanonicalDomain;

use super::admission::PeerScope;
use super::document::{ProfileRequestRatesDocument, ProfileRequestsDocument};
use super::error::{ConfigError, ConfigSection};
use super::limits::MAX_LOCAL_DOMAINS;
use super::snapshot::peer_domain;

/// The largest rate or burst a configuration may name. It only keeps the
/// token arithmetic well inside `f64`'s exact integers; no deployment's
/// useful value is near it.
pub const MAX_REQUESTS_PER_MINUTE: u32 = 1_000_000;

/// The most tracked remote domains a configuration may allow.
pub const MAX_TRACKED_DOMAINS: usize = 65_536;

/// The most remote domains whose buckets are tracked at once, by default.
pub const DEFAULT_TRACKED_DOMAINS: usize = 1024;

/// A token bucket: `per_minute` tokens accrue each minute up to `burst`,
/// and a request costs one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestRate {
    pub per_minute: u32,
    pub burst: u32,
}

/// What one served domain allows its remote domains to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileRequestRates {
    /// Each remote domain's own bucket.
    pub per_domain: RequestRate,
    /// The bucket shared by every remote domain of the served domain, so
    /// that many domains together cannot exceed what the host can answer.
    pub global: RequestRate,
}

impl ProfileRequestRates {
    /// The defaults: 20 reads a minute for each remote domain with a burst
    /// of 60, and 300 a minute for all of them together.
    ///
    /// The burst is what one remote member joining a room with local
    /// members may ask at once: each local member costs up to three reads
    /// (vCard, vCard4 and nick), so 60 covers a room of 20 local members
    /// seen by one joiner, and takes three minutes of the steady rate to
    /// refill. The global bucket is fifteen domains' steady rate; larger
    /// deployments raise both (see the planning note).
    pub const DEFAULT: Self = Self {
        per_domain: RequestRate {
            per_minute: 20,
            burst: 60,
        },
        global: RequestRate {
            per_minute: 300,
            burst: 300,
        },
    };
}

impl Default for ProfileRequestRates {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The configured allowances: the table's values, and what each served
/// domain overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRequestLimits {
    default: ProfileRequestRates,
    servers: BTreeMap<CanonicalDomain, ProfileRequestRates>,
    max_tracked_domains: usize,
}

impl Default for ProfileRequestLimits {
    fn default() -> Self {
        Self {
            default: ProfileRequestRates::DEFAULT,
            servers: BTreeMap::new(),
            max_tracked_domains: DEFAULT_TRACKED_DOMAINS,
        }
    }
}

impl ProfileRequestLimits {
    /// The same allowance for every served domain, tracking at most
    /// `max_tracked_domains` buckets (at least one).
    pub fn uniform(rates: ProfileRequestRates, max_tracked_domains: usize) -> Self {
        Self {
            default: rates,
            servers: BTreeMap::new(),
            max_tracked_domains: max_tracked_domains.max(1),
        }
    }

    /// The same limits with `rates` for `server`.
    #[must_use]
    pub fn with_server(mut self, server: CanonicalDomain, rates: ProfileRequestRates) -> Self {
        self.servers.insert(server, rates);
        self
    }

    /// What the served domain `server` allows.
    pub fn for_server(&self, server: &CanonicalDomain) -> &ProfileRequestRates {
        self.servers.get(server).unwrap_or(&self.default)
    }

    /// The most (served domain, remote domain) buckets kept at once.
    pub fn max_tracked_domains(&self) -> usize {
        self.max_tracked_domains
    }
}

/// Read the table and its per-server entries. An entry must name a served
/// domain, once.
pub(super) fn profile_requests(
    document: &ProfileRequestsDocument,
    local: &BTreeSet<CanonicalDomain>,
    scope: PeerScope,
) -> Result<ProfileRequestLimits, ConfigError> {
    let default = rates(&document.rates, ProfileRequestRates::DEFAULT)?;
    let max_tracked_domains = match document.max_tracked_domains {
        None => DEFAULT_TRACKED_DOMAINS,
        Some(value) if (1..=MAX_TRACKED_DOMAINS).contains(&value) => value,
        Some(_) => return Err(ConfigError::ProfileRequestOutOfRange("max_tracked_domains")),
    };
    if document.servers.len() > MAX_LOCAL_DOMAINS {
        return Err(ConfigError::TooManyEntries(ConfigSection::ProfileRequests));
    }
    let mut servers = BTreeMap::new();
    for (index, entry) in document.servers.iter().enumerate() {
        let domain = peer_domain(ConfigSection::ProfileRequests, index, &entry.domain, scope)?;
        if !local.contains(&domain) {
            return Err(ConfigError::UnservedProfileRequests { index });
        }
        let overridden = rates(&entry.rates, default)?;
        if servers.insert(domain, overridden).is_some() {
            return Err(ConfigError::Duplicate {
                section: ConfigSection::ProfileRequests,
                index,
            });
        }
    }
    Ok(ProfileRequestLimits {
        default,
        servers,
        max_tracked_domains,
    })
}

/// `document`'s values over `base`, each within range, and together
/// consistent: the global bucket holds at least what one domain's does.
fn rates(
    document: &ProfileRequestRatesDocument,
    base: ProfileRequestRates,
) -> Result<ProfileRequestRates, ConfigError> {
    let pick = |name, value: Option<u32>, base: u32| match value {
        None => Ok(base),
        Some(value) if (1..=MAX_REQUESTS_PER_MINUTE).contains(&value) => Ok(value),
        Some(_) => Err(ConfigError::ProfileRequestOutOfRange(name)),
    };
    let rates = ProfileRequestRates {
        per_domain: RequestRate {
            per_minute: pick(
                "per_domain_per_minute",
                document.per_domain_per_minute,
                base.per_domain.per_minute,
            )?,
            burst: pick(
                "per_domain_burst",
                document.per_domain_burst,
                base.per_domain.burst,
            )?,
        },
        global: RequestRate {
            per_minute: pick(
                "global_per_minute",
                document.global_per_minute,
                base.global.per_minute,
            )?,
            burst: pick("global_burst", document.global_burst, base.global.burst)?,
        },
    };
    if rates.global.per_minute < rates.per_domain.per_minute {
        return Err(ConfigError::InconsistentProfileRequests(
            "global_per_minute",
        ));
    }
    if rates.global.burst < rates.per_domain.burst {
        return Err(ConfigError::InconsistentProfileRequests("global_burst"));
    }
    Ok(rates)
}
