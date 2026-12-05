//! The administrators of a tenant: the accounts whose authority over the
//! tenant is configured rather than granted.
//!
//! A tenant's manifest lists its administrators as canonical bare JIDs
//! (`local@domain`, no resource), the exact identity of each account. They
//! are resolved once, when the manifest is accepted, into a [`TenantAdmins`]
//! the tenant carries ([`crate::server::tenant_routing::ResolvedTenant`]).
//! Every decision that asks whether a caller administers a tenant compares
//! the caller's canonical bare JID with these values for equality
//! ([`TenantAdmins::admits`]); no localpart is ever combined with a domain
//! the caller did not name.
//!
//! An administrator is classified by where its account lives
//! ([`AdminClass`]). Only [`AdminClass::Local`], an account of the tenant's
//! own domain, is resolved today; a JID at any other domain is refused when
//! the manifest is read. The class travels with each administrator so a
//! co-hosted or remote administrator can be admitted without changing the
//! shape callers see.

use std::collections::BTreeSet;
use std::sync::Arc;

use jid::{BareJid, DomainPart};
use waddle_xmpp::identity::{CanonicalBareJid, IdentityError};

/// The environment variable that names the administrators of a single-tenant
/// deployment that runs without a tenant manifest: bare JIDs separated by
/// commas, spaces, tabs or line breaks.
pub const SERVER_ADMINS_ENV: &str = "WADDLE_SERVER_ADMINS";

/// Where an administrator's account lives, relative to the tenant it
/// administers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminClass {
    /// An account of the tenant's own domain.
    Local,
}

/// One configured administrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantAdmin {
    jid: BareJid,
    class: AdminClass,
}

impl TenantAdmin {
    /// The administrator's canonical bare JID.
    pub fn jid(&self) -> &BareJid {
        &self.jid
    }

    /// Where the administrator's account lives.
    pub fn class(&self) -> AdminClass {
        self.class
    }
}

/// An administrator entry the tenant cannot resolve.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TenantAdminsError {
    /// The entry is not the canonical text of a bare JID: a resource, an
    /// upper-case letter, a trailing dot or anything else the identity
    /// profile would rewrite.
    #[error("admin {entry:?} is not a canonical bare JID (local@domain): {reason}")]
    NotCanonical {
        entry: String,
        reason: IdentityError,
    },
    /// The entry names a domain, not an account.
    #[error("admin {entry:?} has no localpart")]
    NoLocalpart { entry: String },
    /// The entry is an account of another domain than the tenant's own.
    #[error("admin {entry:?} is not an account of the tenant's domain {domain}")]
    ForeignDomain { entry: String, domain: String },
    /// The entry appears twice.
    #[error("admin {entry:?} is listed more than once")]
    Duplicate { entry: String },
}

/// The resolved administrators of one tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantAdmins {
    domain: DomainPart,
    admins: Arc<[TenantAdmin]>,
    jids: Arc<[BareJid]>,
}

impl TenantAdmins {
    /// A tenant at `domain` with no administrator: a single-tenant
    /// deployment configured with none, or a test.
    pub fn none(domain: &DomainPart) -> Self {
        Self {
            domain: domain.clone(),
            admins: Arc::from(Vec::new()),
            jids: Arc::from(Vec::new()),
        }
    }

    /// Resolve `entries`, the administrators of the tenant whose own domain
    /// is `domain`. Each entry must be the exact canonical text of a bare JID
    /// at `domain`; a duplicate is refused rather than merged. An empty list
    /// resolves to no administrator ([`Self::none`]).
    pub fn parse<S: AsRef<str>>(
        domain: &DomainPart,
        entries: &[S],
    ) -> Result<Self, TenantAdminsError> {
        let mut admins = Vec::with_capacity(entries.len());
        let mut seen = BTreeSet::new();
        for entry in entries {
            let entry = entry.as_ref();
            let jid = CanonicalBareJid::parse_exact(entry).map_err(|reason| {
                TenantAdminsError::NotCanonical {
                    entry: entry.to_owned(),
                    reason,
                }
            })?;
            if jid.localpart().is_none() {
                return Err(TenantAdminsError::NoLocalpart {
                    entry: entry.to_owned(),
                });
            }
            let class = classify(domain, &jid).ok_or_else(|| TenantAdminsError::ForeignDomain {
                entry: entry.to_owned(),
                domain: domain.as_str().to_owned(),
            })?;
            if !seen.insert(jid.as_str().to_owned()) {
                return Err(TenantAdminsError::Duplicate {
                    entry: entry.to_owned(),
                });
            }
            admins.push(TenantAdmin {
                jid: jid.into_bare_jid(),
                class,
            });
        }
        let jids = admins.iter().map(|admin| admin.jid.clone()).collect();
        Ok(Self {
            domain: domain.clone(),
            admins: Arc::from(admins),
            jids,
        })
    }

    /// Resolve [`SERVER_ADMINS_ENV`] for the single-tenant deployment whose
    /// account domain is `domain`. An unset or empty variable names no
    /// administrator.
    pub fn from_env(domain: &DomainPart) -> Result<Self, TenantAdminsError> {
        let value = std::env::var(SERVER_ADMINS_ENV).unwrap_or_default();
        Self::parse_list(domain, &value)
    }

    /// Resolve a list separated by commas, spaces, tabs or line breaks (LF or
    /// CRLF).
    pub fn parse_list(domain: &DomainPart, value: &str) -> Result<Self, TenantAdminsError> {
        let entries: Vec<&str> = value
            .split([',', ' ', '\n', '\r', '\t'])
            .filter(|entry| !entry.is_empty())
            .collect();
        Self::parse(domain, &entries)
    }

    /// The domain of the tenant these administer.
    pub fn domain(&self) -> &DomainPart {
        &self.domain
    }

    /// Whether `caller` is exactly one of the administrators. The comparison
    /// is the equality of canonical bare JIDs: another account of the same
    /// name at another domain, or the same account with a different case, is
    /// not an administrator.
    pub fn admits(&self, caller: &BareJid) -> bool {
        self.jids.iter().any(|admin| admin == caller)
    }

    /// The administrators' bare JIDs.
    pub fn jids(&self) -> &[BareJid] {
        &self.jids
    }

    /// The administrators with their classes.
    pub fn admins(&self) -> &[TenantAdmin] {
        &self.admins
    }

    /// Whether no administrator is configured.
    pub fn is_empty(&self) -> bool {
        self.admins.is_empty()
    }
}

fn classify(tenant_domain: &DomainPart, jid: &CanonicalBareJid) -> Option<AdminClass> {
    (jid.domain().as_str() == tenant_domain.as_str()).then_some(AdminClass::Local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn domain(text: &str) -> DomainPart {
        DomainPart::from_str(text).expect("domain")
    }

    fn jid(text: &str) -> BareJid {
        BareJid::from_str(text).expect("jid")
    }

    #[test]
    fn resolves_canonical_bare_jids_of_the_tenants_own_domain() {
        let admins = TenantAdmins::parse(
            &domain("waddle.social"),
            &["rawkode@waddle.social", "icepuma@waddle.social"],
        )
        .expect("admins");
        assert_eq!(
            admins.jids(),
            &[jid("rawkode@waddle.social"), jid("icepuma@waddle.social")]
        );
        assert!(admins
            .admins()
            .iter()
            .all(|admin| admin.class() == AdminClass::Local));
    }

    #[test]
    fn refuses_entries_that_are_not_exactly_an_account_of_the_domain() {
        let domain = domain("waddle.social");
        for refused in [
            "rawkode",
            "@waddle.social",
            "waddle.social",
            "Rawkode@waddle.social",
            "rawkode@Waddle.Social",
            "rawkode@waddle.social.",
            "rawkode@waddle.social/phone",
            "rawkode@muc.waddle.social",
            "rawkode@spaces.waddle.social",
            "rawkode@example.com",
            "rawkode@waddle.social@example.com",
            "stra\u{df}e@waddle.social",
        ] {
            assert!(
                TenantAdmins::parse(&domain, &[refused]).is_err(),
                "{refused:?} must be refused"
            );
        }
        assert!(matches!(
            TenantAdmins::parse(&domain, &["rawkode@waddle.social", "rawkode@waddle.social"]),
            Err(TenantAdminsError::Duplicate { .. })
        ));
    }

    #[test]
    fn an_empty_list_names_no_administrator() {
        let none = TenantAdmins::parse::<&str>(&domain("waddle.social"), &[]).expect("empty");
        assert!(none.is_empty());
        assert_eq!(none, TenantAdmins::none(&domain("waddle.social")));
        assert!(!none.admits(&jid("rawkode@waddle.social")));
    }

    #[test]
    fn admits_only_the_exact_canonical_jid() {
        let admins = TenantAdmins::parse(&domain("waddle.social"), &["rawkode@waddle.social"])
            .expect("admins");
        assert!(admins.admits(&jid("rawkode@waddle.social")));
        // The same localpart at another domain, another account at this
        // domain, and a service address are not the administrator.
        assert!(!admins.admits(&jid("rawkode@rawkode.chat")));
        assert!(!admins.admits(&jid("rawkode@muc.waddle.social")));
        assert!(!admins.admits(&jid("icepuma@waddle.social")));
        assert!(!admins.admits(&jid("waddle.social")));
    }

    #[test]
    fn parses_a_list_written_with_any_separator() {
        let admins = TenantAdmins::parse_list(
            &domain("waddle.social"),
            " rawkode@waddle.social,icepuma@waddle.social\r\nrandax@waddle.social\t",
        )
        .expect("admins");
        assert_eq!(admins.jids().len(), 3);
        assert!(TenantAdmins::parse_list(&domain("waddle.social"), "")
            .expect("empty")
            .is_empty());
        assert!(TenantAdmins::parse_list(&domain("waddle.social"), "rawkode").is_err());
    }
}
