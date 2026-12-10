//! Tenant database writer occupancy, by call site (#3312).
//!
//! Every tenant file has one writer thread, and an interactive transaction
//! holds it from `BEGIN IMMEDIATE` to commit, rollback, drop or idle timeout,
//! so a slow call site delays every other queued job (including the DB
//! actor's). `waddle-tenancy` measures each transaction on the owner thread
//! and reports to the observer installed here.
//!
//! | metric (Prometheus name)            | attributes        | meaning |
//! |-------------------------------------|-------------------|---------|
//! | `waddle_db_writer_hold_seconds`     | `site`, `outcome` | closure start (or `BEGIN` acquired) to end |
//! | `waddle_db_writer_wait_seconds`     | `site`            | queued to closure start (or `BEGIN` acquired) |
//! | `waddle_db_tx_statements`           | `site`            | statements the caller ran |
//! | `waddle_db_tx_max_gap_seconds`      | `site`            | longest idle gap between commands |
//! | `waddle_db_job_wait_seconds`        | `site`            | autocommit job: queued to started |
//! | `waddle_db_job_run_seconds`         | `site`            | autocommit job: started to finished |
//! | `waddle_db_writer_batch_size`       | —                 | write commands that shared one transaction |
//! | `waddle_db_writer_commits_total`    | `outcome`         | batch `COMMIT`s (`commit` or `failed`) |
//!
//! An interactive transaction is measured from its `BEGIN IMMEDIATE`
//! acquired. For a write closure command, `wait` is queued until the closure
//! starts (the batch's `BEGIN IMMEDIATE`, for its first member, is taken just
//! before and is part of the wait) and `hold` is the closure's start until
//! the batch `COMMIT` returns, or until the member's own rollback.
//!
//! The writer runs the write commands already queued in one transaction with
//! one `COMMIT` (group commit). The per-transaction series stay per command:
//! `wait` is queued until the command's closure starts, and `hold` is the
//! closure's start to the end of its transaction, so a command that ran
//! before others in its batch holds until their closures and the shared
//! `COMMIT` are done, because it is acknowledged only then.
//!
//! Prepared-statement cache of the tenant database connections (counters,
//! `role` is `writer` or `reader`):
//!
//! | metric (Prometheus name)                  | attributes         | meaning |
//! |-------------------------------------------|--------------------|---------|
//! | `waddle_db_stmt_cache_prepares_total`     | `role`, `result`   | statement prepares by cache result |
//! | `waddle_db_stmt_cache_evictions_total`    | `role`             | statements dropped to stay within the bound |
//! | `waddle_db_stmt_cache_clears_total`       | `role`             | cache flushes after a schema change |
//! | `waddle_db_schema_changes_total`          | —                  | real schema changes the writer observed |
//!
//! `site` is a `#[track_caller]` source location, not a tenant: see
//! [`DbSite`]. Where a wrapper is an `async fn` or a trait method the label
//! is the wrapper's own call line rather than its caller's; that label is
//! coarse but still bounded.

use waddle_tenancy::{
    set_tx_observer, BatchEnd, BatchReport, JobReport, StmtCacheReport, TxObserver, TxReport,
};

use super::attributes::{DbPrepareResult, DbRole, DbSite, DbTxOutcome};
use super::SECOND_SCALE_BUCKETS;

/// Seconds boundaries reaching down to 100 µs, up to 10 s: writer holds are
/// usually sub-millisecond, and the tail past 250 ms is what matters.
const SECONDS_BUCKETS: [f64; 14] = [
    0.0001, 0.0005, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Write commands per group commit, up to the default cap of 16 and past it
/// for a larger configured cap.
const BATCH_SIZE_BUCKETS: [f64; 8] = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0];

/// Statements per transaction; the long tail is the interesting part.
const STATEMENT_BUCKETS: [f64; 9] = [1.0, 2.0, 3.0, 5.0, 8.0, 13.0, 21.0, 55.0, 144.0];

struct Observer;

static OBSERVER: Observer = Observer;

/// Install the tenant database observer. Idempotent; call once the meter
/// provider is installed (instruments bind to the provider live at first use).
pub fn install_db_writer_observer() {
    let _already_installed = !set_tx_observer(&OBSERVER);
}

impl TxObserver for Observer {
    fn tx_finished(&self, report: &TxReport) {
        let site = DbSite::from(report.site);
        crate::histogram_record!(
            "waddle.db.writer.wait",
            "s",
            "Time a write transaction queued for its tenant file's single writer, by call site.",
            buckets: SECONDS_BUCKETS,
            report.wait.as_secs_f64(),
            site,
        );
        let Some(outcome) = DbTxOutcome::from_end(report.end) else {
            return;
        };
        crate::histogram_record!(
            "waddle.db.writer.hold",
            "s",
            "Time a write transaction held its tenant file's single writer, by call site and how it ended.",
            buckets: SECONDS_BUCKETS,
            report.hold.as_secs_f64(),
            site,
            outcome,
        );
        crate::histogram_record!(
            "waddle.db.tx.statements",
            "{statement}",
            "Statements a write transaction ran before it ended, by call site.",
            buckets: STATEMENT_BUCKETS,
            report.statements as f64,
            site,
        );
        crate::histogram_record!(
            "waddle.db.tx.max_gap",
            "s",
            "Longest time the writer sat idle waiting for the caller between commands of one write transaction, by call site.",
            buckets: SECOND_SCALE_BUCKETS,
            report.max_gap.as_secs_f64(),
            site,
        );
    }

    fn job_finished(&self, report: &JobReport) {
        let site = DbSite::from(report.site);
        crate::histogram_record!(
            "waddle.db.job.wait",
            "s",
            "Time an autocommit job queued on a tenant file's owner thread, by call site.",
            buckets: SECONDS_BUCKETS,
            report.wait.as_secs_f64(),
            site,
        );
        crate::histogram_record!(
            "waddle.db.job.run",
            "s",
            "Time an autocommit job ran on a tenant file's owner thread, by call site.",
            buckets: SECONDS_BUCKETS,
            report.run.as_secs_f64(),
            site,
        );
    }

    fn batch_finished(&self, report: &BatchReport) {
        crate::histogram_record!(
            "waddle.db.writer.batch_size",
            "{transaction}",
            "Write commands that shared one write transaction and its COMMIT on a tenant file's writer (group commit); a command that ran alone is a batch of one.",
            buckets: BATCH_SIZE_BUCKETS,
            report.size as f64,
        );
        let outcome = match report.end {
            BatchEnd::Committed => DbTxOutcome::Commit,
            BatchEnd::CommitFailed => DbTxOutcome::Failed,
            BatchEnd::RolledBack => return,
        };
        crate::counter_add!(
            "waddle.db.writer.commits",
            "{commit}",
            "COMMITs the tenant file writer issued for a batch of write commands, by outcome (`commit` or `failed`).",
            1,
            outcome,
        );
    }

    fn stmt_cache_flushed(&self, report: &StmtCacheReport) {
        let role = DbRole::from(report.role);
        for (result, count) in [
            (DbPrepareResult::Hit, report.hits),
            (DbPrepareResult::Fill, report.fills),
            (DbPrepareResult::FirstUse, report.first_use),
            (DbPrepareResult::Ineligible, report.ineligible),
        ] {
            if count > 0 {
                crate::counter_add!(
                    "waddle.db.stmt_cache.prepares",
                    "{statement}",
                    "Tenant database statement prepares by connection role and prepared-statement cache result.",
                    count,
                    role,
                    result,
                );
            }
        }
        if report.evictions > 0 {
            crate::counter_add!(
                "waddle.db.stmt_cache.evictions",
                "{statement}",
                "Prepared statements dropped from a tenant connection's cache to stay within its bound, by connection role.",
                report.evictions,
                role,
            );
        }
        if report.clears > 0 {
            crate::counter_add!(
                "waddle.db.stmt_cache.clears",
                "{flush}",
                "Tenant connection statement caches flushed because the schema changed, by connection role.",
                report.clears,
                role,
            );
        }
        if report.schema_epoch_changes > 0 {
            crate::counter_add!(
                "waddle.db.schema.changes",
                "{change}",
                "Real tenant database schema changes (the schema cookie moved), counting a change made inside a transaction once when it happens and again when the transaction ends.",
                report.schema_epoch_changes,
            );
        }
    }
}
