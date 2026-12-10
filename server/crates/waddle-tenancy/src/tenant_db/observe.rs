//! Observability seam for the owner thread: how long each call site holds the
//! tenant file's single writer (#3312).
//!
//! `waddle-tenancy` cannot depend on the metrics macros (`waddle-xmpp` depends
//! on this crate), so it reports through a process-wide [`TxObserver`] that a
//! higher crate installs once with [`set_tx_observer`]. With no observer
//! installed every report is dropped after a single atomic load.
//!
//! # Call-site labels
//!
//! A [`TxSite`] is the [`Location`] of the code that asked for the
//! transaction or job. Entry points are `#[track_caller]` non-`async`
//! functions that capture the location before returning their future, because
//! `#[track_caller]` has no effect on an `async fn`. Wrappers that want the
//! label of *their* caller do the same and pass the [`TxSite`] down. The label
//! set is the set of `begin`/`execute` call lines in the source, so it is
//! bounded at compile time and carries no tenant, JID or SQL.

use std::collections::HashMap;
use std::panic::Location;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// The source location a transaction or job was requested from.
#[derive(Debug, Clone, Copy)]
pub struct TxSite(&'static Location<'static>);

/// The most distinct labels ever produced; later sites share [`OVERFLOW_LABEL`].
/// Far above the ~350 production call sites, it only guards against a
/// generated-code explosion.
const MAX_LABELS: usize = 2048;

/// Label of every site past [`MAX_LABELS`].
pub const OVERFLOW_LABEL: &str = "other";

type LabelKey = (&'static str, u32, u32);

static LABELS: Mutex<Option<HashMap<LabelKey, &'static str>>> = Mutex::new(None);

impl TxSite {
    /// The location of the caller. A `#[track_caller]` function that calls
    /// this reports its own caller instead.
    #[must_use]
    #[track_caller]
    pub fn caller() -> Self {
        Self(Location::caller())
    }

    /// A crate-relative `crate/path/in/src.rs:line` label, interned so a
    /// report allocates nothing after the first time a site is seen.
    #[must_use]
    pub fn label(self) -> &'static str {
        let loc = self.0;
        let key = (loc.file(), loc.line(), loc.column());
        let Ok(mut guard) = LABELS.lock() else {
            return OVERFLOW_LABEL;
        };
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(label) = map.get(&key) {
            return label;
        }
        if map.len() >= MAX_LABELS {
            return OVERFLOW_LABEL;
        }
        let label: &'static str = Box::leak(format_label(loc.file(), loc.line()).into_boxed_str());
        map.insert(key, label);
        label
    }
}

/// `crates/waddle-server/src/ingress/commit/implementation.rs` at line 135
/// becomes `server/ingress/commit/implementation.rs:135`. Two crates can have
/// a `mod.rs:100`, so the crate name stays; the `crates/waddle-` and `src/`
/// noise goes. Paths outside that layout keep their full text.
fn format_label(file: &str, line: u32) -> String {
    let file = file.replace('\\', "/");
    let trimmed = file.split_once("crates/waddle-").map_or_else(
        || file.clone(),
        |(_, rest)| match rest.split_once("/src/") {
            Some((krate, path)) => format!("{krate}/{path}"),
            None => rest.to_owned(),
        },
    );
    format!("{trimmed}:{line}")
}

/// Why a write transaction stopped holding the writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxEnd {
    /// `COMMIT` succeeded.
    Commit,
    /// The caller rolled back explicitly.
    Rollback,
    /// The handle was dropped without commit or rollback.
    Drop,
    /// No command arrived within the idle timeout; rolled back.
    IdleTimeout,
    /// `COMMIT` failed, or the engine ended the transaction on its own.
    Failed,
    /// `BEGIN IMMEDIATE` never succeeded; the writer was never held.
    BeginFailed,
}

/// One finished write transaction.
#[derive(Debug, Clone, Copy)]
pub struct TxReport {
    pub site: TxSite,
    /// Queued to `BEGIN IMMEDIATE` acquired (to the failure for `BeginFailed`).
    /// For a write closure command, queued to the start of its closure.
    pub wait: Duration,
    /// `BEGIN` acquired to the end. Zero for `BeginFailed`. For a write
    /// closure command, the start of its closure to the batch `COMMIT` (or to
    /// its own rollback).
    pub hold: Duration,
    /// Statements sent by the caller, excluding commit and rollback.
    pub statements: u64,
    /// The longest gap the owner thread sat idle waiting for the caller's next
    /// command, counting the gap before commit and the idle timeout itself.
    pub max_gap: Duration,
    pub end: TxEnd,
}

/// One finished autocommit job (or closure transaction) on the owner thread.
#[derive(Debug, Clone, Copy)]
pub struct JobReport {
    pub site: TxSite,
    /// Queued to started: the time spent behind other work on the owner.
    pub wait: Duration,
    /// Started to finished.
    pub run: Duration,
}

/// How the transaction of a write batch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchEnd {
    /// `COMMIT` succeeded.
    Committed,
    /// `COMMIT` failed; nothing of the batch is durable.
    CommitFailed,
    /// No `COMMIT` was issued: every member failed or the transaction was
    /// rolled back.
    RolledBack,
}

/// One finished write transaction on the owner thread: the group of queued
/// commands that shared a `BEGIN IMMEDIATE` .. `COMMIT`. A command that ran
/// alone is a batch of one.
#[derive(Debug, Clone, Copy)]
pub struct BatchReport {
    /// Commands whose closure ran in the transaction, failed ones included.
    pub size: u64,
    pub end: BatchEnd,
}

/// Which kind of connection an owner thread is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnRole {
    /// The tenant file's single writer.
    Writer,
    /// A read-only connection.
    Reader,
}

/// Prepared-statement cache activity of one connection since its last report.
/// Every field is a count of events; nothing identifies a tenant or a
/// statement, so the label space is the two roles.
#[derive(Debug, Clone, Copy)]
pub struct StmtCacheReport {
    pub role: ConnRole,
    /// Prepares served from the cache.
    pub hits: u64,
    /// Prepares of an admitted statement that was not cached yet (first
    /// admission, or after an eviction, a schema flush or a failed run).
    pub fills: u64,
    /// Uncached prepares of a statement seen for the first time.
    pub first_use: u64,
    /// Uncached prepares of DDL, `PRAGMA`, unrecognised or over-long SQL.
    pub ineligible: u64,
    /// Statements dropped to stay within the per-connection bound.
    pub evictions: u64,
    /// Cache flushes caused by a schema epoch move.
    pub clears: u64,
    /// Schema epoch moves, i.e. real schema changes the writer observed.
    pub schema_epoch_changes: u64,
}

/// Receives reports from owner threads. Called on the owner thread after the
/// transaction ended, so it must be cheap and must not block.
pub trait TxObserver: Send + Sync {
    fn tx_finished(&self, report: &TxReport);
    fn job_finished(&self, report: &JobReport);
    /// A write batch ended. Called before the batch's held members are
    /// acknowledged (but after the reports of members that failed on their
    /// own and were answered earlier), so a caller that sees its
    /// acknowledgement sees the commit counted. A held member's own report
    /// follows this one, as it is acknowledged.
    fn batch_finished(&self, _report: &BatchReport) {}
    /// Statement cache activity, batched per finished operation.
    fn stmt_cache_flushed(&self, _report: &StmtCacheReport) {}
}

static OBSERVER: OnceLock<&'static dyn TxObserver> = OnceLock::new();

/// Install the process-wide observer. Returns `false` if one is already set.
pub fn set_tx_observer(observer: &'static dyn TxObserver) -> bool {
    OBSERVER.set(observer).is_ok()
}

pub(crate) fn report_tx(report: &TxReport) {
    if let Some(observer) = OBSERVER.get() {
        observer.tx_finished(report);
    }
}

pub(crate) fn report_batch(report: &BatchReport) {
    if let Some(observer) = OBSERVER.get() {
        observer.batch_finished(report);
    }
}

pub(crate) fn report_stmt_cache(report: &StmtCacheReport) {
    if let Some(observer) = OBSERVER.get() {
        observer.stmt_cache_flushed(report);
    }
}

pub(crate) fn report_job(report: &JobReport) {
    if let Some(observer) = OBSERVER.get() {
        observer.job_finished(report);
    }
}

#[cfg(test)]
mod tests {
    use super::format_label;

    #[test]
    fn labels_are_crate_relative() {
        assert_eq!(
            format_label(
                "crates/waddle-server/src/ingress/commit/implementation.rs",
                135
            ),
            "server/ingress/commit/implementation.rs:135"
        );
        assert_eq!(
            format_label("crates/waddle-db/src/database.rs", 9),
            "db/database.rs:9"
        );
        assert_eq!(
            format_label("crates/waddle-tenancy/tests/x.rs", 7),
            "tenancy/tests/x.rs:7"
        );
        assert_eq!(format_label("elsewhere/x.rs", 1), "elsewhere/x.rs:1");
    }
}
