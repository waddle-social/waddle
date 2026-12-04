//! The `tenant` attribute: which served tenant a metric sample or span is for.
//!
//! The value is the operator-controlled [`TenantId`] of a tenant manifest
//! (its canonical DNS-domain identifier), never an account, a JID, a room, a
//! host header or any other input. Two things keep it bounded:
//!
//! - [`TenantLabel`] is built only from a [`TenantId`] (a validated canonical
//!   domain, which no JID is) and only yields a tenant the server has
//!   published with [`set_served_tenants`]. Every other tenant, and every
//!   path that has none, is [`TenantLabel::UNKNOWN`] (`"unknown"`).
//! - The served set holds at most [`MAX_TENANT_LABELS`] tenants and at most
//!   [`MAX_INTERNED_TENANTS`] distinct ids are ever interned over the life of
//!   the process, so a long-running process that sees many manifest
//!   generations cannot grow the label space without bound. Tenants beyond
//!   either cap are `unknown`.
//!
//! The label space is therefore at most `MAX_TENANT_LABELS + 1` values at any
//! moment (the served tenants and `unknown`).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, RwLock};

use waddle_broker_core::identity::TenantId;

use super::sealed;
use super::MetricAttribute;

/// The most tenants whose id is exported as a `tenant` value at once. Tenants
/// of a larger served set beyond this many (in id order) are `unknown`.
pub const MAX_TENANT_LABELS: usize = 32;

/// The most distinct tenant ids interned over the process lifetime, counting
/// ids retired by a manifest reload. Past it a new id is `unknown`.
pub const MAX_INTERNED_TENANTS: usize = 256;

/// The `tenant` value of every tenant that is unresolved, not served, or past
/// a cap.
const UNKNOWN: &str = "unknown";

/// Key of the span field and metric attribute.
pub const TENANT_KEY: &str = "tenant";

static SERVED: RwLock<Option<HashSet<&'static str>>> = RwLock::new(None);
static INTERNED: Mutex<Option<HashMap<String, &'static str>>> = Mutex::new(None);

/// `tenant` — the manifest tenant id of a served tenant, or `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TenantLabel(&'static str);

impl TenantLabel {
    /// The label of a tenant that is unresolved, not served, or past a cap.
    pub const UNKNOWN: Self = Self(UNKNOWN);

    /// The label of `tenant`: its id when it is in the served set, otherwise
    /// [`Self::UNKNOWN`]. Takes a [`TenantId`] so no JID or free text can be
    /// passed in.
    #[must_use]
    pub fn of(tenant: &TenantId) -> Self {
        let Ok(served) = SERVED.read() else {
            return Self::UNKNOWN;
        };
        served
            .as_ref()
            .and_then(|set| set.get(tenant.as_str()))
            .map_or(Self::UNKNOWN, |id| Self(id))
    }

    /// The label of a tenant that may be absent: [`Self::UNKNOWN`] for none.
    #[must_use]
    pub fn of_optional(tenant: Option<&TenantId>) -> Self {
        tenant.map_or(Self::UNKNOWN, Self::of)
    }

    /// The exported value: a served tenant id or `unknown`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl Default for TenantLabel {
    fn default() -> Self {
        Self::UNKNOWN
    }
}

impl sealed::Sealed for TenantLabel {}
impl MetricAttribute for TenantLabel {
    fn key(&self) -> &'static str {
        TENANT_KEY
    }

    fn value(&self) -> &'static str {
        self.0
    }
}

/// Publish the tenants this process serves, replacing the previous set.
///
/// Call it whenever the routing table changes. Tenants are taken in id order
/// and only the first [`MAX_TENANT_LABELS`] are exported by name; ids that
/// would exceed [`MAX_INTERNED_TENANTS`] over the process lifetime are
/// `unknown`.
pub fn set_served_tenants<'a>(tenants: impl IntoIterator<Item = &'a TenantId>) {
    let mut ids: Vec<&str> = tenants.into_iter().map(TenantId::as_str).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.truncate(MAX_TENANT_LABELS);

    let Ok(mut interned) = INTERNED.lock() else {
        return;
    };
    let interned = interned.get_or_insert_with(HashMap::new);
    let mut next = HashSet::with_capacity(ids.len());
    for id in ids {
        if let Some(existing) = interned.get(id) {
            next.insert(*existing);
        } else if interned.len() < MAX_INTERNED_TENANTS {
            // Bounded by MAX_INTERNED_TENANTS: the only leak in this module.
            let leaked: &'static str = Box::leak(id.to_owned().into_boxed_str());
            interned.insert(id.to_owned(), leaked);
            next.insert(leaked);
        }
    }
    if let Ok(mut served) = SERVED.write() {
        *served = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(raw: &str) -> TenantId {
        TenantId::parse(raw).expect("valid tenant id")
    }

    /// One test body: the served set is process-global, so the cases run in
    /// sequence rather than as parallel tests.
    #[test]
    fn labels_are_served_tenant_ids_or_unknown() {
        let acme = id("acme.example");
        let globex = id("globex.example");

        // Nothing published yet: everything is unknown.
        assert_eq!(TenantLabel::of(&acme), TenantLabel::UNKNOWN);
        assert_eq!(TenantLabel::of_optional(None).value(), "unknown");

        set_served_tenants([&acme, &globex]);
        assert_eq!(TenantLabel::of(&acme).value(), "acme.example");
        assert_eq!(TenantLabel::of(&globex).value(), "globex.example");
        assert_eq!(TenantLabel::of(&acme).key(), "tenant");
        // A tenant this process does not serve is unknown, not its own series.
        assert_eq!(TenantLabel::of(&id("other.example")).value(), "unknown");

        // A reload that drops a tenant drops its label.
        set_served_tenants([&globex]);
        assert_eq!(TenantLabel::of(&acme).value(), "unknown");
        assert_eq!(TenantLabel::of(&globex).value(), "globex.example");

        // The served set is capped.
        let many: Vec<TenantId> = (0..MAX_TENANT_LABELS + 8)
            .map(|n| id(&format!("t{n:03}.example")))
            .collect();
        set_served_tenants(many.iter());
        let named = many
            .iter()
            .filter(|tenant| TenantLabel::of(tenant) != TenantLabel::UNKNOWN)
            .count();
        assert_eq!(named, MAX_TENANT_LABELS);

        set_served_tenants([]);
    }

    #[test]
    fn a_jid_is_not_a_tenant_id() {
        // The only constructor input is a validated canonical domain, so a
        // JID or free text cannot be turned into a label.
        for raw in [
            "alice@acme.example",
            "alice@acme.example/web",
            "room@muc.acme.example",
            "Acme Example",
            "",
        ] {
            assert!(TenantId::parse(raw).is_err(), "{raw:?}");
        }
    }
}
