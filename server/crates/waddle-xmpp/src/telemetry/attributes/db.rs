//! Attributes of the tenant database writer metrics (#3312).

use waddle_tenancy::{TxEnd, TxSite};

use super::sealed;
use super::MetricAttribute;

/// `site` — the crate-relative `crate/path.rs:line` of the code that began a
/// database transaction or job.
///
/// The value is the `#[track_caller]` location of a call site in this source
/// tree, interned by `waddle-tenancy`: a compile-time constant per site, so
/// the label space is the number of call sites (a few hundred) and never
/// grows with tenants, accounts or traffic. Past a hard cap of 2048 distinct
/// sites the value is `other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbSite(&'static str);

impl From<TxSite> for DbSite {
    fn from(site: TxSite) -> Self {
        Self(site.label())
    }
}

impl DbSite {
    /// The label text, for tests and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl sealed::Sealed for DbSite {}
impl MetricAttribute for DbSite {
    fn key(&self) -> &'static str {
        "site"
    }

    fn value(&self) -> &'static str {
        self.0
    }
}

/// `outcome` — why a write transaction stopped holding the writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbTxOutcome {
    Commit,
    Rollback,
    /// The handle was dropped without commit or rollback.
    Drop,
    IdleTimeout,
    /// `COMMIT` failed or the engine ended the transaction.
    Failed,
}

impl DbTxOutcome {
    /// Every value, for tests.
    pub const ALL: [Self; 5] = [
        Self::Commit,
        Self::Rollback,
        Self::Drop,
        Self::IdleTimeout,
        Self::Failed,
    ];

    /// `None` for [`TxEnd::BeginFailed`]: the writer was never held.
    #[must_use]
    pub const fn from_end(end: TxEnd) -> Option<Self> {
        match end {
            TxEnd::Commit => Some(Self::Commit),
            TxEnd::Rollback => Some(Self::Rollback),
            TxEnd::Drop => Some(Self::Drop),
            TxEnd::IdleTimeout => Some(Self::IdleTimeout),
            TxEnd::Failed => Some(Self::Failed),
            TxEnd::BeginFailed => None,
        }
    }
}

impl sealed::Sealed for DbTxOutcome {}
impl MetricAttribute for DbTxOutcome {
    fn key(&self) -> &'static str {
        "outcome"
    }

    fn value(&self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Rollback => "rollback",
            Self::Drop => "drop",
            Self::IdleTimeout => "idle_timeout",
            Self::Failed => "failed",
        }
    }
}
