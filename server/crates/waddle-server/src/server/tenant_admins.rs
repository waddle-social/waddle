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
//! ([`AdminClass`]):
//!
//! - [`AdminClass::Local`]: an account of the tenant's own domain.
//! - [`AdminClass::CoHosted`]: an account of another tenant this server
//!   hosts, authenticated by that tenant's own accounts. It is an
//!   administrator only while that tenant is active.
//! - [`AdminClass::Unresolved`]: a JID whose domain is no active tenant of
//!   this server (a tenant that was removed or has not loaded yet, a remote
//!   domain). The entry is inert: it admits nobody, and the authority it
//!   would carry returns when its home tenant is active again.
//!
//! A manifest is read without knowing the other tenants, so
//! [`TenantAdmins::parse`] yields only `Local` and `Unresolved` entries.
//! [`TenantAdmins::resolved_against`] promotes an entry whose domain is an
//! active tenant to `CoHosted`; the server does so each time it builds a
//! tenant's scope, so a decision always reads the tenants active now.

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
    /// An account of another tenant this server hosts, which is active.
    CoHosted,
    /// A JID at a domain that is no active tenant of this server: inert.
    Unresolved,
}

impl AdminClass {
    /// Whether an administrator of this class holds authority.
    pub fn is_active(self) -> bool {
        !matches!(self, Self::Unresolved)
    }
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
    /// The entry is at a service domain of the tenant (`muc.<domain>`,
    /// `spaces.<domain>`), which has no accounts.
    #[error(
        "admin {entry:?} is at a service domain of the tenant {domain}, not an account domain"
    )]
    ServiceDomain { entry: String, domain: String },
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
    /// that is not at a service domain of the tenant; a duplicate is refused
    /// rather than merged. An entry at the tenant's own domain is
    /// [`AdminClass::Local`], any other is [`AdminClass::Unresolved`] until
    /// [`Self::resolved_against`] finds its home tenant active. An empty list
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
            let class = classify(domain, &jid).ok_or_else(|| TenantAdminsError::ServiceDomain {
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
        Ok(Self::from_admins(domain.clone(), admins))
    }

    fn from_admins(domain: DomainPart, admins: Vec<TenantAdmin>) -> Self {
        let jids = admins
            .iter()
            .filter(|admin| admin.class.is_active())
            .map(|admin| admin.jid.clone())
            .collect();
        Self {
            domain,
            admins: Arc::from(admins),
            jids,
        }
    }

    /// These administrators with every entry outside the tenant's own domain
    /// classified against the tenants active now: `hosted` says whether a
    /// domain is the account domain of an active tenant. An entry whose
    /// home is active is [`AdminClass::CoHosted`]; any other is
    /// [`AdminClass::Unresolved`] and admits nobody. Idempotent.
    #[must_use]
    pub fn resolved_against(&self, hosted: impl Fn(&str) -> bool) -> Self {
        let admins = self
            .admins
            .iter()
            .map(|admin| {
                let class = if admin.class == AdminClass::Local {
                    AdminClass::Local
                } else if hosted(admin.jid.domain().as_str()) {
                    AdminClass::CoHosted
                } else {
                    AdminClass::Unresolved
                };
                TenantAdmin {
                    jid: admin.jid.clone(),
                    class,
                }
            })
            .collect();
        Self::from_admins(self.domain.clone(), admins)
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

    /// Whether `caller`, the bare JID of an authenticated session (never an
    /// address a stanza claims), is exactly one of the active administrators.
    /// The comparison is the equality of canonical bare JIDs: another account
    /// of the same name at another domain, or the same account with a
    /// different case, is not an administrator, and an
    /// [`AdminClass::Unresolved`] entry admits nobody.
    pub fn admits(&self, caller: &BareJid) -> bool {
        self.jids.iter().any(|admin| admin == caller)
    }

    /// The bare JIDs of the active administrators: [`AdminClass::Local`] and
    /// [`AdminClass::CoHosted`] entries, not unresolved ones.
    pub fn jids(&self) -> &[BareJid] {
        &self.jids
    }

    /// Every configured administrator with its class, inert ones included.
    pub fn admins(&self) -> &[TenantAdmin] {
        &self.admins
    }

    /// Whether no administrator is configured.
    pub fn is_empty(&self) -> bool {
        self.admins.is_empty()
    }
}

/// `Local` for the tenant's own domain, `Unresolved` for any other domain
/// that is not one of the tenant's service domains, `None` for those.
fn classify(tenant_domain: &DomainPart, jid: &CanonicalBareJid) -> Option<AdminClass> {
    let domain = jid.domain().as_str();
    let own = tenant_domain.as_str();
    if domain == own {
        return Some(AdminClass::Local);
    }
    let is_service = ["muc", "spaces"].iter().any(|prefix| {
        domain
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('.'))
            == Some(own)
    });
    (!is_service).then_some(AdminClass::Unresolved)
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
    fn refuses_entries_that_are_not_exactly_a_canonical_account_jid() {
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
    fn another_domain_is_unresolved_until_its_tenant_is_active() {
        let own = domain("waddle.social");
        let admins = TenantAdmins::parse(
            &own,
            &[
                "rawkode@waddle.social",
                "david@rawkode.academy",
                "x@gone.example",
            ],
        )
        .expect("admins");
        let classes: Vec<_> = admins.admins().iter().map(TenantAdmin::class).collect();
        assert_eq!(
            classes,
            [
                AdminClass::Local,
                AdminClass::Unresolved,
                AdminClass::Unresolved
            ]
        );
        // As read, only the tenant's own account administers.
        assert!(admins.admits(&jid("rawkode@waddle.social")));
        assert!(!admins.admits(&jid("david@rawkode.academy")));

        let resolved = admins.resolved_against(|domain| domain == "rawkode.academy");
        let classes: Vec<_> = resolved.admins().iter().map(TenantAdmin::class).collect();
        assert_eq!(
            classes,
            [
                AdminClass::Local,
                AdminClass::CoHosted,
                AdminClass::Unresolved
            ]
        );
        assert!(resolved.admits(&jid("david@rawkode.academy")));
        assert!(!resolved.admits(&jid("x@gone.example")));
        assert_eq!(resolved.jids().len(), 2);
        assert_eq!(resolved.admins().len(), 3);

        // The home tenant going away makes the entry inert again.
        let gone = resolved.resolved_against(|_| false);
        assert!(!gone.admits(&jid("david@rawkode.academy")));
        assert!(gone.admits(&jid("rawkode@waddle.social")));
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
