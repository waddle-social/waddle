//! Attributes of the tenant database writer metrics (#3312).

use waddle_tenancy::{ConnRole, TxEnd, TxSite};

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

/// `role` — which kind of tenant database connection: the file's single
/// writer or one of its read-only connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbRole {
    Writer,
    Reader,
}

impl From<ConnRole> for DbRole {
    fn from(role: ConnRole) -> Self {
        match role {
            ConnRole::Writer => Self::Writer,
            ConnRole::Reader => Self::Reader,
        }
    }
}

impl sealed::Sealed for DbRole {}
impl MetricAttribute for DbRole {
    fn key(&self) -> &'static str {
        "role"
    }

    fn value(&self) -> &'static str {
        match self {
            Self::Writer => "writer",
            Self::Reader => "reader",
        }
    }
}

/// `result` — how a statement prepare was served by the connection's
/// prepared-statement cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbPrepareResult {
    /// Reused a cached statement.
    Hit,
    /// Prepared an admitted statement that was not cached yet.
    Fill,
    /// Prepared uncached: the statement was seen for the first time.
    FirstUse,
    /// Prepared uncached: DDL, `PRAGMA`, unrecognised or over-long SQL.
    Ineligible,
}

impl DbPrepareResult {
    /// Every value, for tests.
    pub const ALL: [Self; 4] = [Self::Hit, Self::Fill, Self::FirstUse, Self::Ineligible];
}

impl sealed::Sealed for DbPrepareResult {}
impl MetricAttribute for DbPrepareResult {
    fn key(&self) -> &'static str {
        "result"
    }

    fn value(&self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Fill => "fill",
            Self::FirstUse => "first_use",
            Self::Ineligible => "ineligible",
        }
    }
}
