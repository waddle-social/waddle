//! Group commit: the writer runs the write-transaction commands that are
//! already queued in one transaction, with one `COMMIT`.
//!
//! # What a batch is
//!
//! When the owner thread takes a [`WriteCmd`] it opens one
//! `BEGIN IMMEDIATE`, runs that command's closure, and then keeps taking
//! write commands that are *already queued* (`try_recv`, no linger) into the
//! same transaction, until the cap (`group_commit_max`) or the execution
//! budget (`group_commit_budget`, checked before each further command) is
//! reached, the queue is empty, or the next message is not a write command.
//! A `Msg::Job`, `Msg::Begin` or `Msg::Shutdown` ends the batch and is served
//! after the `COMMIT`, so nothing is reordered around it. One `COMMIT` then
//! covers the batch. With a cap of 1 every command is its own transaction.
//!
//! # Isolation between members
//!
//! The first member runs exactly as a lone transaction does: no savepoint,
//! and if it fails the transaction is rolled back and the batch ends (nothing
//! else is in it yet), so a batch of one is the old code path. Every later
//! member runs under `SAVEPOINT waddle_batch_member`: it is released when the
//! closure succeeds, and rolled back to and released when the closure fails
//! or panics, which undoes only that member's statements (including any
//! savepoints it left open). The first member needs no savepoint because the
//! later members' savepoints never reach back before themselves, and its own
//! failure ends the batch; a savepoint there would only cost statements.
//!
//! # Acknowledgement
//!
//! A successful member's reply is held until the batch `COMMIT` has
//! returned; a failed member's reply is sent as soon as its own rollback is
//! done, because nothing about it depends on the commit. If the `COMMIT`
//! fails, the transaction is rolled back and every held member receives the
//! failure with the mapping a lone transaction gets: the `COMMIT` error, or
//! the poisoning error if the connection could not be returned to
//! autocommit.
//!
//! # A member that ends the shared transaction
//!
//! [`Tx`](super::Tx) refuses `BEGIN`, `COMMIT`, `END` and `ROLLBACK` (not
//! `ROLLBACK TO`) and any statement naming the batch savepoint before they
//! run, also inside `execute_batch` scripts and behind comments. So no
//! closure can commit, and none can hide a commit behind a new `BEGIN`.
//!
//! The engine can still end the transaction by itself: a runtime error that
//! is not a constraint violation (a malformed JSON value, an integer
//! overflow) rolls back the whole transaction, savepoints included, and
//! `INSERT OR ROLLBACK` does so on purpose. `Tx` checks after every
//! statement whether the connection fell back to autocommit; if so that
//! statement and every later one on the same `Tx` fail with
//! `TransactionEnded` without running, so a closure never executes a
//! statement outside the transaction. The batch then finds the transaction
//! gone after the member. Because nothing in it can have issued `COMMIT`,
//! the only cause is a rollback: nothing was committed. The offending member
//! gets its own error, the batch ends, and every member already held gets
//! `BatchRolledBack`, which is definite and retryable. Closures are `FnOnce`
//! and are not re-run.
//!
//! Where the savepoint itself cannot be trusted (`RELEASE` or `ROLLBACK TO`
//! fails and cannot be repaired) the writer rolls the whole transaction back
//! and the held members get `CommitOutcomeUnknown`: that path does not claim
//! more than it can prove.
//!
//! # Schema changes
//!
//! A member that changes the schema ends the batch: it is committed
//! together with the members before it and nothing is added after it. The
//! statement-cache epoch logic (`schema_check`, `flush_schema_epoch`,
//! `schema_rolled_back_to`) runs exactly as in a lone transaction, because
//! the savepoint statements go through the same `raw_execute` path.

use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

use super::{panic_message, Msg, Tx, Worker};
use crate::tenant_db::error::TenantDbError;
use crate::tenant_db::observe::{report_batch, report_tx, BatchEnd, BatchReport};
use crate::tenant_db::observe::{TxEnd, TxReport, TxSite};
use crate::tenant_db::options::TenantDbOptions;
use crate::tenant_db::tx::SavepointStep;

/// The savepoint every member after the first runs under. Closures that use
/// savepoints of their own nest inside it.
const SAVEPOINT: &str = "SAVEPOINT waddle_batch_member";
const ROLLBACK_TO: &str = "ROLLBACK TO SAVEPOINT waddle_batch_member";
const RELEASE: &str = "RELEASE SAVEPOINT waddle_batch_member";

/// Limits of one batch, from the tenant's options.
pub(super) struct GroupCommit {
    max: usize,
    budget: Duration,
}

impl GroupCommit {
    pub(super) fn from_options(opts: &TenantDbOptions) -> Self {
        Self {
            max: opts.group_commit_max.max(1),
            budget: opts.group_commit_budget,
        }
    }
}

/// A caller's reply, held while its transaction is not settled.
pub(crate) trait Pending: Send {
    /// Send what the closure returned: the value after a commit, or the
    /// closure's own error.
    fn deliver(self: Box<Self>);
    /// Send `error` in place of the closure's result.
    fn fail(self: Box<Self>, error: TenantDbError);
}

/// A closure's result, not yet delivered.
pub(crate) struct Ran {
    ok: bool,
    pending: Box<dyn Pending>,
}

/// A queued write-transaction closure with its reply channel, type erased.
pub(crate) trait WriteJob: Send {
    /// The caller no longer waits; the closure must not run.
    fn abandoned(&self) -> bool;
    fn run(self: Box<Self>, tx: &mut Tx<'_>) -> Ran;
    /// The transaction could not be opened: answer with `error`.
    fn reject(self: Box<Self>, error: TenantDbError);
}

pub(crate) struct WriteCmd {
    site: TxSite,
    queued: Instant,
    job: Box<dyn WriteJob>,
}

impl WriteCmd {
    /// The command for closure `f`, and the receiver of its result.
    pub(crate) fn new<T, E, F>(
        site: TxSite,
        queued: Instant,
        f: F,
    ) -> (Self, oneshot::Receiver<Result<T, E>>)
    where
        T: Send + 'static,
        E: From<TenantDbError> + Send + 'static,
        F: FnOnce(&mut Tx<'_>) -> Result<T, E> + Send + 'static,
    {
        let (reply, rx) = oneshot::channel();
        // The closure runs on the owner thread, which has no span of its
        // own: run it in the caller's.
        let span = tracing::Span::current();
        let job = Box::new(TypedJob { span, f, reply });
        (Self { site, queued, job }, rx)
    }
}

struct TypedJob<T, E, F> {
    span: tracing::Span,
    f: F,
    reply: oneshot::Sender<Result<T, E>>,
}

struct TypedPending<T, E> {
    reply: oneshot::Sender<Result<T, E>>,
    result: Result<T, E>,
}

impl<T: Send, E: From<TenantDbError> + Send> Pending for TypedPending<T, E> {
    fn deliver(self: Box<Self>) {
        let _ = self.reply.send(self.result);
    }

    fn fail(self: Box<Self>, error: TenantDbError) {
        let _ = self.reply.send(Err(E::from(error)));
    }
}

impl<T, E, F> WriteJob for TypedJob<T, E, F>
where
    T: Send + 'static,
    E: From<TenantDbError> + Send + 'static,
    F: FnOnce(&mut Tx<'_>) -> Result<T, E> + Send + 'static,
{
    fn abandoned(&self) -> bool {
        self.reply.is_closed()
    }

    fn run(self: Box<Self>, tx: &mut Tx<'_>) -> Ran {
        let Self { span, f, reply } = *self;
        let result = match catch_unwind(AssertUnwindSafe(|| span.in_scope(|| f(tx)))) {
            Ok(result) => result,
            Err(payload) => Err(E::from(TenantDbError::Panicked(panic_message(
                payload.as_ref(),
            )))),
        };
        Ran {
            ok: result.is_ok(),
            pending: Box::new(TypedPending { reply, result }),
        }
    }

    fn reject(self: Box<Self>, error: TenantDbError) {
        let _ = self.reply.send(Err(E::from(error)));
    }
}

/// A member that succeeded and waits for the batch to commit.
struct Held {
    pending: Box<dyn Pending>,
    report: TxReport,
    started: Instant,
}

struct Batch {
    held: Vec<Held>,
    /// Closures that ran, failed ones included.
    ran: u64,
    /// `BEGIN IMMEDIATE` returned.
    opened: Instant,
}

enum Flow {
    More,
    Stop,
}

impl Worker {
    /// Serve `first` and the write commands queued behind it as one
    /// transaction. Returns the message that ended the batch, if any, which
    /// the caller serves next.
    pub(super) fn serve_write_batch(
        &mut self,
        first: WriteCmd,
        rx: &mut UnboundedReceiver<Msg>,
    ) -> Option<Msg> {
        if first.job.abandoned() {
            return None;
        }
        if let Err(error) = self.begin_write() {
            self.reject_first(first, error);
            return None;
        }
        let mut batch = Batch {
            held: Vec::new(),
            ran: 0,
            opened: Instant::now(),
        };
        let mut carried = None;
        if matches!(self.run_member(first, false, &mut batch), Flow::More) {
            carried = self.pull_members(rx, &mut batch);
        }
        self.settle(batch);
        carried
    }

    fn begin_write(&mut self) -> Result<(), TenantDbError> {
        self.check_poisoned()
            .and_then(|()| self.ensure_autocommit())
            .and_then(|()| self.retrying("BEGIN IMMEDIATE"))
    }

    fn reject_first(&self, first: WriteCmd, error: TenantDbError) {
        report_tx(&TxReport {
            site: first.site,
            wait: Instant::now().saturating_duration_since(first.queued),
            hold: Duration::ZERO,
            statements: 0,
            max_gap: Duration::ZERO,
            end: TxEnd::BeginFailed,
        });
        first.job.reject(error);
    }

    /// Take the write commands already queued, in order, while the batch has
    /// room. Returns the first message that is not a write command.
    fn pull_members(&mut self, rx: &mut UnboundedReceiver<Msg>, batch: &mut Batch) -> Option<Msg> {
        while self.has_room(batch) {
            match rx.try_recv() {
                Ok(Msg::Write(cmd)) if cmd.job.abandoned() => {}
                Ok(Msg::Write(cmd)) => {
                    if matches!(self.run_member(cmd, true, batch), Flow::Stop) {
                        return None;
                    }
                }
                Ok(other) => return Some(other),
                Err(_) => return None,
            }
        }
        None
    }

    fn has_room(&self, batch: &Batch) -> bool {
        batch.ran < self.group.max as u64 && batch.opened.elapsed() < self.group.budget
    }

    /// Run one member's closure. `nested` members (every one after the first)
    /// run under their own savepoint.
    fn run_member(&mut self, cmd: WriteCmd, nested: bool, batch: &mut Batch) -> Flow {
        let WriteCmd { site, queued, job } = cmd;
        let started = Instant::now();
        let mut report = TxReport {
            site,
            wait: started.saturating_duration_since(queued),
            // For a member, hold is its closure start to the end of its
            // transaction: the batch COMMIT for a member that succeeded
            // (its acknowledgement waits for the members behind it), or its
            // own rollback for one that failed.
            hold: Duration::ZERO,
            statements: 0,
            max_gap: Duration::ZERO,
            end: TxEnd::Rollback,
        };
        batch.ran += 1;
        if nested {
            if let Err(error) = self.savepoint_sql(SavepointStep::Open, SAVEPOINT) {
                job.reject(error.clone());
                return self.after_lost_member(report, started, batch, error);
            }
        }
        let statements = Cell::new(0);
        let ran = job.run(&mut Tx::new(self, &statements));
        report.statements = statements.get();
        if matches!(self.conn.is_autocommit(), Ok(true)) {
            return self.member_ended_transaction(ran, report, started, batch);
        }
        match (ran.ok, nested) {
            (true, _) => self.keep_member(ran, report, started, nested, batch),
            (false, true) => self.undo_member(ran, report, started, batch),
            (false, false) => self.fail_first(ran, report, started),
        }
    }

    /// The closure succeeded: release its savepoint and hold its reply.
    fn keep_member(
        &mut self,
        ran: Ran,
        report: TxReport,
        started: Instant,
        nested: bool,
        batch: &mut Batch,
    ) -> Flow {
        if nested {
            if let Err(error) = self.savepoint_sql(SavepointStep::Release, RELEASE) {
                // The savepoint is in an unknown state: undo the member and
                // stop adding to the batch.
                ran.pending.fail(error.clone());
                self.undo_savepoint(report, started, batch, error);
                return Flow::Stop;
            }
        }
        let flow = if self.schema_dirty.get() {
            Flow::Stop
        } else {
            Flow::More
        };
        batch.held.push(Held {
            pending: ran.pending,
            report,
            started,
        });
        flow
    }

    /// A nested closure failed or panicked: undo only its statements and
    /// answer it with its own error.
    fn undo_member(
        &mut self,
        ran: Ran,
        mut report: TxReport,
        started: Instant,
        batch: &mut Batch,
    ) -> Flow {
        match self.rollback_to_member() {
            Ok(()) => {
                report.hold = started.elapsed();
                report_tx(&report);
                ran.pending.deliver();
                Flow::More
            }
            Err(error) => {
                ran.pending.deliver();
                self.undo_savepoint(report, started, batch, error);
                Flow::Stop
            }
        }
    }

    /// Run a statement on the batch savepoint, or the fault injected for it.
    fn savepoint_sql(&self, step: SavepointStep, sql: &str) -> Result<(), TenantDbError> {
        let injected = self
            .faults
            .fail_next_savepoint_step
            .compare_exchange(step as u8, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if injected {
            if self.faults.savepoint_fault_ends_tx.load(Ordering::Acquire) {
                let _ = self.raw_execute("ROLLBACK", &[]);
            }
            return Err(TenantDbError::Sql(
                "injected batch savepoint failure".to_owned(),
            ));
        }
        self.raw_execute(sql, &[]).map(|_| ())
    }

    /// Roll back to the member's savepoint and release it.
    fn rollback_to_member(&mut self) -> Result<(), TenantDbError> {
        self.savepoint_sql(SavepointStep::RollbackTo, ROLLBACK_TO)?;
        self.savepoint_sql(SavepointStep::Release, RELEASE)?;
        Ok(())
    }

    /// Undo a member whose savepoint release failed, or fall back to rolling
    /// the whole transaction back when even that is impossible.
    fn undo_savepoint(
        &mut self,
        mut report: TxReport,
        started: Instant,
        batch: &mut Batch,
        cause: TenantDbError,
    ) {
        match self.rollback_to_member() {
            Ok(()) => {
                report.hold = started.elapsed();
                report_tx(&report);
            }
            Err(_) => {
                report.hold = started.elapsed();
                report_tx(&report);
                self.abort_batch(batch, &cause);
            }
        }
    }

    /// The first member failed: nothing else is in the transaction, so roll
    /// all of it back, as a lone transaction does.
    fn fail_first(&mut self, ran: Ran, mut report: TxReport, started: Instant) -> Flow {
        let restored = self.restore_autocommit();
        report.hold = started.elapsed();
        report_tx(&report);
        match restored {
            Ok(()) => ran.pending.deliver(),
            Err(poisoned) => ran.pending.fail(poisoned),
        }
        Flow::Stop
    }

    /// The savepoint of a member could not be opened and its closure did not
    /// run. Earlier members are unaffected unless the transaction is gone.
    fn after_lost_member(
        &mut self,
        mut report: TxReport,
        started: Instant,
        batch: &mut Batch,
        cause: TenantDbError,
    ) -> Flow {
        report.hold = started.elapsed();
        report_tx(&report);
        if matches!(self.conn.is_autocommit(), Ok(true)) {
            self.fail_held(batch, &TenantDbError::BatchRolledBack, TxEnd::Failed);
        } else {
            tracing::warn!(error = %cause, "tenant db batch member savepoint failed");
        }
        Flow::Stop
    }

    /// The closure left the connection in autocommit: it committed or rolled
    /// back the shared transaction (see the module notes).
    fn member_ended_transaction(
        &mut self,
        ran: Ran,
        mut report: TxReport,
        started: Instant,
        batch: &mut Batch,
    ) -> Flow {
        tracing::warn!(
            path = %self.path.display(),
            held = batch.held.len(),
            "tenant db batch member ended the shared transaction"
        );
        if ran.ok {
            ran.pending.fail(TenantDbError::TransactionEnded);
        } else {
            ran.pending.deliver();
        }
        report.end = TxEnd::Failed;
        report.hold = started.elapsed();
        report_tx(&report);
        self.fail_held(batch, &TenantDbError::BatchRolledBack, TxEnd::Failed);
        Flow::Stop
    }

    /// Roll the whole transaction back because the batch savepoint can no
    /// longer be trusted. Every held member receives
    /// [`TenantDbError::CommitOutcomeUnknown`] (or the poisoning error): the
    /// savepoint state is unknown, so this path does not claim that nothing
    /// was committed, and never reports the savepoint's own SQL error, which
    /// would read as a definite failure.
    fn abort_batch(&mut self, batch: &mut Batch, cause: &TenantDbError) {
        tracing::warn!(error = %cause, "tenant db batch aborted: savepoint state unknown");
        let error = self
            .restore_autocommit()
            .err()
            .unwrap_or(TenantDbError::CommitOutcomeUnknown);
        self.fail_held(batch, &error, TxEnd::Failed);
    }

    /// Answer every held member with `error`.
    fn fail_held(&self, batch: &mut Batch, error: &TenantDbError, end: TxEnd) {
        for mut held in batch.held.drain(..) {
            held.report.end = end;
            held.report.hold = held.started.elapsed();
            report_tx(&held.report);
            held.pending.fail(error.clone());
        }
    }

    /// End the batch: `COMMIT`, record it, then acknowledge the members that
    /// succeeded. The batch is counted before any reply is sent, so a caller
    /// that sees its acknowledgement also sees its commit in the stats.
    fn settle(&mut self, mut batch: Batch) {
        let size = batch.ran;
        let committed = if batch.held.is_empty() {
            self.finish_without_commit();
            None
        } else {
            Some(self.commit())
        };
        let end = match &committed {
            None => BatchEnd::RolledBack,
            Some(Ok(())) => BatchEnd::Committed,
            Some(Err(_)) => BatchEnd::CommitFailed,
        };
        self.flush_schema_epoch();
        self.flush_cache_stats();
        self.stats.batch(size, end != BatchEnd::RolledBack);
        report_batch(&BatchReport { size, end });
        match committed {
            Some(Ok(())) => Self::acknowledge_held(&mut batch),
            Some(Err(error)) => self.fail_held(&mut batch, &error, TxEnd::Failed),
            None => {}
        }
    }

    /// Every member failed, or an abort already answered them.
    fn finish_without_commit(&mut self) {
        if let Err(error) = self.restore_autocommit() {
            tracing::warn!(path = %self.path.display(), error = %error, "tenant db batch rollback failed");
        }
    }

    fn acknowledge_held(batch: &mut Batch) {
        for mut held in batch.held.drain(..) {
            held.report.end = TxEnd::Commit;
            held.report.hold = held.started.elapsed();
            report_tx(&held.report);
            held.pending.deliver();
        }
    }

    /// `COMMIT`, retried on busy. On failure the connection is returned to
    /// autocommit and the error that every member receives is returned: the
    /// commit error, or the poisoning error if the rollback failed.
    fn commit(&mut self) -> Result<(), TenantDbError> {
        let committed = if self
            .faults
            .fail_next_batch_commit
            .swap(false, Ordering::AcqRel)
        {
            Err(TenantDbError::Sql(
                "injected batch commit failure".to_owned(),
            ))
        } else {
            self.retrying("COMMIT")
        };
        committed.map_err(|error| self.restore_autocommit().err().unwrap_or(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tenant_db::tx_control::BATCH_SAVEPOINT;

    #[test]
    fn statements_name_the_guarded_savepoint() {
        assert_eq!(SAVEPOINT, format!("SAVEPOINT {BATCH_SAVEPOINT}"));
        assert_eq!(
            ROLLBACK_TO,
            format!("ROLLBACK TO SAVEPOINT {BATCH_SAVEPOINT}")
        );
        assert_eq!(RELEASE, format!("RELEASE SAVEPOINT {BATCH_SAVEPOINT}"));
    }
}
