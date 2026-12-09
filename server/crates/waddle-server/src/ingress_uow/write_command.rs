//! Ingress commands that run as one synchronous closure on the tenant's
//! writer thread.
//!
//! [`IngressUnitOfWork::write_command`] is the closure counterpart of
//! [`IngressUnitOfWork::begin_with_timeouts`]: it performs the same entry
//! (the epoch lock first, a refusal of an epoch this binary does not
//! implement, then the lineage attestation for a durable database) and the
//! same entry telemetry, but inside `Database::write`. The writer thread is
//! therefore held only for the command's own statements and never across an
//! await. [`IngressUnitOfWork::write_command_default`] is the counterpart of
//! [`IngressUnitOfWork::begin`], which has no bound of its own.
use std::future::Future;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use waddle_db::TxSite;
use waddle_xmpp::ingress::ProtocolEpoch;
use waddle_xmpp::telemetry::attributes::{IngressEntryAuthorityKind, IngressEntryOutcome};
use waddle_xmpp::telemetry::authority::record_ingress_entry;
use waddle_xmpp_core::xep0359::StanzaId;

use super::{
    announce_recorded_candidates, DbRetryClass, IngressLineage, IngressUnitOfWork, IngressUowError,
    RecordedCandidates,
};
use crate::db::{lineage, DatabaseError, WriteTransaction};
use crate::ingress_substrate::{
    enter_ingress_write_transaction, record_entry_outcome, IngressEntryError,
};
use crate::notification_outbox::NotificationClass;

/// The command has not started; the writer thread has not reached it.
const QUEUED: u8 = 0;
/// The writer thread started the command.
const ENTERED: u8 = 1;
/// The caller's acquisition deadline passed first; the command must not run.
const WITHDRAWN: u8 = 2;
/// The command returned [`Settle::Commit`] and the writer thread is committing.
/// A transaction failure seen in this state is a failure of the COMMIT itself.
const COMMITTING: u8 = 3;

/// How a failure of the COMMIT statement itself is reported, as opposed to a
/// failure of the command's own statements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitFailure {
    /// The database error, like [`super::IngressUowTransaction::commit`].
    Database,
    /// A failure that is neither a serialization failure nor a deadlock leaves
    /// the outcome unknown, like `commit_transaction` of the ingress commit.
    Ambiguous,
}

/// How a command that returned a value ends its transaction.
#[derive(Debug)]
pub enum Settle<T> {
    /// Commit the transaction and return the value.
    Commit(T),
    /// Roll the transaction back and still return the value, for a command
    /// whose normal outcome is "nothing was written".
    Rollback(T),
}

/// A command's view of its entered transaction.
pub struct IngressWrite<'t, 'a, 'b> {
    tx: &'t mut WriteTransaction<'a, 'b>,
    protocol_epoch: ProtocolEpoch,
    lineage: IngressLineage,
    /// Shared with the unit of work; read when the command asks, so the gate
    /// is observed at the same point of the transaction as
    /// [`super::IngressUowTransaction::host_grant_attachment`] observes it.
    host_grant_gate: Arc<crate::permissions::host_grant::HostGrantAttachmentGate>,
    /// Whether room observation is enabled, read once after the entry like
    /// the snapshot an [`super::IngressUowTransaction`] carries.
    room_observers_enabled: bool,
    /// Candidates the command recorded; announced after the commit.
    recorded_notification_candidates: RecordedCandidates,
}

impl<'a, 'b> IngressWrite<'_, 'a, 'b> {
    /// The protocol epoch locked at the start of the command.
    pub fn protocol_epoch(&self) -> ProtocolEpoch {
        self.protocol_epoch
    }

    /// The lineage attestation verified on this same transaction.
    pub fn lineage(&self) -> &IngressLineage {
        &self.lineage
    }

    /// What this replica established about the host-grant store, if it has,
    /// read now.
    pub fn host_grant_attachment(
        &self,
    ) -> Option<crate::permissions::host_grant::HostGrantAttachment> {
        self.host_grant_gate.current()
    }

    /// Whether room observation is enabled, as it was when the command
    /// entered its transaction.
    pub fn room_observers_enabled(&self) -> bool {
        self.room_observers_enabled
    }

    /// Note a notification candidate the command inserted. The outbox is
    /// woken and the candidate logged only after the transaction commits, and
    /// not at all when it rolls back.
    pub(crate) fn record_notification_candidate(
        &mut self,
        stanza_id: StanzaId,
        class: NotificationClass,
    ) {
        self.recorded_notification_candidates
            .push((stanza_id, class));
    }

    /// The transaction for the command's own statements. Raw SQL stays
    /// confined to ingress repositories, as for [`super::IngressUowTransaction`].
    pub(crate) fn transaction_mut(&mut self) -> &mut WriteTransaction<'a, 'b> {
        self.tx
    }

    /// The transaction for statements of a test suite outside this crate.
    #[cfg(feature = "test-support")]
    pub fn test_transaction_mut(&mut self) -> &mut WriteTransaction<'a, 'b> {
        self.tx
    }
}

/// Why a command's closure did not commit.
enum Refusal<T> {
    /// The command or its entry failed.
    Failed(IngressUowError),
    /// The transaction around the command failed: acquiring it, committing
    /// it, or the command panicked.
    Transaction(IngressUowError),
    /// The command asked for a rollback and returned this value.
    RolledBack(T),
}

/// Only the database's own transaction handling converts a bare
/// [`DatabaseError`]; the command's errors arrive as [`IngressUowError`].
impl<T> From<DatabaseError> for Refusal<T> {
    fn from(error: DatabaseError) -> Self {
        Self::Transaction(error.into())
    }
}

impl<T> From<IngressUowError> for Refusal<T> {
    fn from(error: IngressUowError) -> Self {
        Self::Failed(error)
    }
}

impl IngressUnitOfWork {
    /// Run `command` as one write transaction on the writer thread.
    ///
    /// `acquisition` bounds the wait for the writer, like the lock bound of
    /// [`Self::begin_with_timeouts`]: when it passes before the writer starts
    /// the command, the command never runs and the answer is
    /// [`IngressUowError::Timeout`]. Once the writer has started it, the
    /// command runs to completion even if this future is dropped.
    ///
    /// The transaction commits when the command returns
    /// [`Settle::Commit`], and rolls back on [`Settle::Rollback`], on an
    /// error and on a panic (reported as a database error). The command
    /// must not block on anything but the database.
    ///
    /// Notification candidates the command recorded are announced to the
    /// outbox after the commit has returned, as for
    /// [`super::IngressUowTransaction::commit`], and never after a rollback.
    ///
    /// Reported as a write transaction at the call site of the caller.
    #[track_caller]
    pub fn write_command<T, F>(
        &self,
        acquisition: Duration,
        command: F,
    ) -> impl Future<Output = Result<T, IngressUowError>> + '_
    where
        T: Send + 'static,
        F: FnOnce(&mut IngressWrite<'_, '_, '_>) -> Result<Settle<T>, IngressUowError>
            + Send
            + 'static,
    {
        self.write_command_at(TxSite::caller(), acquisition, command)
    }

    /// [`Self::write_command`] for a call site captured by a wrapper.
    pub async fn write_command_at<T, F>(
        &self,
        site: TxSite,
        acquisition: Duration,
        command: F,
    ) -> Result<T, IngressUowError>
    where
        T: Send + 'static,
        F: FnOnce(&mut IngressWrite<'_, '_, '_>) -> Result<Settle<T>, IngressUowError>
            + Send
            + 'static,
    {
        self.run_write_command(site, Some(acquisition), CommitFailure::Database, command)
            .await
    }

    /// [`Self::write_command`] for a command whose caller must not treat a
    /// failed COMMIT as a clean failure: when the writer's COMMIT fails with
    /// anything but a serialization failure or a deadlock, the answer is
    /// [`IngressUowError::AmbiguousCommit`] (the transaction may or may not
    /// have become durable). Failures of the command's own statements, of
    /// acquiring the transaction, and a panic are reported as by
    /// [`Self::write_command`].
    #[track_caller]
    pub fn write_command_unknown_outcome<T, F>(
        &self,
        acquisition: Duration,
        command: F,
    ) -> impl Future<Output = Result<T, IngressUowError>> + '_
    where
        T: Send + 'static,
        F: FnOnce(&mut IngressWrite<'_, '_, '_>) -> Result<Settle<T>, IngressUowError>
            + Send
            + 'static,
    {
        self.run_write_command(
            TxSite::caller(),
            Some(acquisition),
            CommitFailure::Ambiguous,
            command,
        )
    }

    /// The closure counterpart of [`Self::begin`]: [`Self::write_command`]
    /// with the writer acquired as `begin` acquires it, by the database's own
    /// default acquisition and with no bound of the caller's choosing.
    #[track_caller]
    pub fn write_command_default<T, F>(
        &self,
        command: F,
    ) -> impl Future<Output = Result<T, IngressUowError>> + '_
    where
        T: Send + 'static,
        F: FnOnce(&mut IngressWrite<'_, '_, '_>) -> Result<Settle<T>, IngressUowError>
            + Send
            + 'static,
    {
        self.write_command_default_at(TxSite::caller(), command)
    }

    /// [`Self::write_command_default`] for a call site captured by a wrapper.
    pub async fn write_command_default_at<T, F>(
        &self,
        site: TxSite,
        command: F,
    ) -> Result<T, IngressUowError>
    where
        T: Send + 'static,
        F: FnOnce(&mut IngressWrite<'_, '_, '_>) -> Result<Settle<T>, IngressUowError>
            + Send
            + 'static,
    {
        self.run_write_command(site, None, CommitFailure::Database, command)
            .await
    }

    /// `acquisition` of `None` waits for the writer without a bound of its
    /// own, as [`Self::begin`] does.
    async fn run_write_command<T, F>(
        &self,
        site: TxSite,
        acquisition: Option<Duration>,
        commit_failure: CommitFailure,
        command: F,
    ) -> Result<T, IngressUowError>
    where
        T: Send + 'static,
        F: FnOnce(&mut IngressWrite<'_, '_, '_>) -> Result<Settle<T>, IngressUowError>
            + Send
            + 'static,
    {
        let requested = Instant::now();
        // A private in-memory SQLite database is ephemeral by the server's own
        // lineage classification (nothing survives the process, so there is
        // no lineage row to attest); every durable database must attest.
        let attest = !self.db.is_in_memory_sqlite();
        let config = self.lineage.clone();
        let state = Arc::new(AtomicU8::new(QUEUED));
        let started = Arc::clone(&state);
        let host_grant_gate = Arc::clone(&self.host_grant_gate);
        let observations = Arc::clone(&self.observations);
        let write = self.db.write_at(site, move |tx| {
            if started
                .compare_exchange(QUEUED, ENTERED, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(Refusal::Failed(IngressUowError::Timeout));
            }
            let entered = enter_ingress_write_transaction(tx);
            record_entry_outcome(requested, &entered);
            let protocol_epoch = entered.map_err(IngressUowError::from)?;
            let lineage = if attest {
                let verified = lineage::verify_in_write_transaction(tx, &config)
                    .map_err(IngressUowError::Lineage)?;
                IngressLineage::Attested(verified)
            } else {
                IngressLineage::Ephemeral
            };
            let mut write = IngressWrite {
                tx,
                protocol_epoch,
                lineage,
                host_grant_gate,
                room_observers_enabled: observations.load(Ordering::Acquire),
                recorded_notification_candidates: Vec::new(),
            };
            match command(&mut write)? {
                Settle::Commit(value) => {
                    // The writer commits as soon as this closure returns.
                    started.store(COMMITTING, Ordering::Release);
                    Ok((value, write.recorded_notification_candidates))
                }
                Settle::Rollback(value) => Err(Refusal::RolledBack(value)),
            }
        });
        tokio::pin!(write);
        let outcome = match acquisition {
            Some(bound) => tokio::select! {
                biased;
                outcome = &mut write => outcome,
                () = tokio::time::sleep(bound) => {
                    if state
                        .compare_exchange(QUEUED, WITHDRAWN, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        record_entry_outcome::<()>(
                            requested,
                            &Err(IngressEntryError::AcquisitionTimeout),
                        );
                        return Err(IngressUowError::Timeout);
                    }
                    write.await
                }
            },
            None => write.await,
        };
        match outcome {
            Ok((value, recorded)) => {
                // The commit has returned: the candidates are durable, and
                // this is no longer the writer thread.
                announce_recorded_candidates(&self.notification_outbox_wake, recorded);
                Ok(value)
            }
            Err(Refusal::RolledBack(value)) => Ok(value),
            Err(Refusal::Transaction(error))
                if commit_failure == CommitFailure::Ambiguous
                    && state.load(Ordering::Acquire) == COMMITTING =>
            {
                Err(ambiguous_unless_retryable(error))
            }
            Err(Refusal::Failed(error) | Refusal::Transaction(error)) => {
                if state.load(Ordering::Acquire) == QUEUED {
                    // The writer never reached the command: acquiring the
                    // transaction itself failed.
                    record_ingress_entry(
                        IngressEntryAuthorityKind::Unattested,
                        IngressEntryOutcome::Failed,
                        requested.elapsed(),
                    );
                }
                Err(error)
            }
        }
    }
}

/// The answer for a failed COMMIT whose outcome is unknown: a serialization
/// failure or deadlock is a clean failure the caller may retry, anything else
/// may have committed.
fn ambiguous_unless_retryable(error: IngressUowError) -> IngressUowError {
    if matches!(
        error.retry_class(),
        DbRetryClass::SerializationFailure | DbRetryClass::Deadlock
    ) {
        error
    } else {
        IngressUowError::AmbiguousCommit
    }
}

/// Run `command` as one write transaction on the writer thread, with
/// `acquisition` bounding only the wait for the writer, as the lock bound of
/// a `begin_immediate` did: when it passes before the writer starts the
/// command, the command never runs and the answer is `timeout()`. A command
/// the writer has started runs to completion even if this future is dropped.
pub(crate) async fn write_within<T, E, F>(
    database: &crate::db::Database,
    acquisition: Duration,
    timeout: fn() -> E,
    command: F,
) -> Result<T, E>
where
    T: Send + 'static,
    E: From<DatabaseError> + Send + 'static,
    F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<T, E> + Send + 'static,
{
    let state = Arc::new(AtomicU8::new(QUEUED));
    let started = Arc::clone(&state);
    let write = database.write(move |tx| {
        if started
            .compare_exchange(QUEUED, ENTERED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(timeout());
        }
        command(tx)
    });
    tokio::pin!(write);
    tokio::select! {
        biased;
        outcome = &mut write => outcome,
        () = tokio::time::sleep(acquisition) => {
            if state
                .compare_exchange(QUEUED, WITHDRAWN, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Err(timeout());
            }
            write.await
        }
    }
}
