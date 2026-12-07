//! The typed transaction entry for ingress correctness writes.
//!
//! Every ingress transaction that attests its physical PostgreSQL connection
//! starts in [`begin_ingress_entry`]. The entry acquires the transaction,
//! fixes its isolation, installs the caller's typed wait bounds, takes the
//! epoch relation prelock, runs the physical attestor on that same
//! connection, proves the ingress protocol epoch, and refuses an epoch this
//! binary does not implement. Only then does it hand back an
//! [`IngressEntryTransaction`].
//!
//! Two types make the entry unavoidable rather than conventional:
//!
//! - [`PreparedAttestedReceiptWriter`] is the witness ingress repositories
//!   need to address schema-qualified relations on an attested pool. Its
//!   fields are private to this module and nothing else constructs it.
//! - [`IngressEntryTransaction`] owns the transaction together with that
//!   witness. The ingress unit of work stores this value, so a unit-of-work
//!   transaction cannot be assembled around a transaction that skipped the
//!   entry.
//!
//! SQLite and PostgreSQL pools without physical attestation use the same
//! entry with [`IngressEntryAuthority::Unattested`]: there is no attestor to
//! run, so the entry takes the V1009 epoch row lock first and, on
//! PostgreSQL, installs the epoch proof settings the guard triggers read.
//!
//! The entry runs on the serving pool, whose attestation covers the physical
//! connection identity and lineage. It does not attest the migration ledger
//! or an epoch manifest per transaction, and the pool type still exposes raw
//! `begin`/`execute`/`query` to other subsystems.

use std::future::Future;
use std::time::Duration;

use waddle_tenancy::TxSite;
use waddle_xmpp::ingress::ProtocolEpoch;
use waddle_xmpp::telemetry::attributes::{IngressEntryAuthorityKind, IngressEntryOutcome};
use waddle_xmpp::telemetry::authority::record_ingress_entry;

use crate::ingress_epoch::{
    acquire_epoch_lock_first, acquire_epoch_lock_first_in_write, discard_database_error,
    read_live_epoch_for_share, set_local_transaction_timeouts, supported_protocol_epoch,
    EpochLockError, IngressSubstrateError,
};
use crate::ingress_retry::DbRetryClass;
use crate::{Database, DatabaseError, Transaction, WriteTransaction};

/// How the entry obtains its transaction from the admission lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressEntryAcquisition {
    /// SQLite takes its write lock up front; PostgreSQL uses a plain begin.
    WriterDefault,
    /// A plain begin on both backends, for transactions that only read.
    Deferred,
}

/// Everything in which ingress transaction openers differ.
#[derive(Clone, Copy)]
pub struct IngressEntryRequest {
    pub acquisition: IngressEntryAcquisition,
    /// Deadline for acquiring the transaction, including pool checkout.
    pub acquisition_deadline: Option<Duration>,
    /// Caller-chosen `(lock, statement)` timeouts installed before the clamp.
    pub explicit_timeouts: Option<(Duration, Duration)>,
}

/// Why the entry refused to hand out a transaction. Database and substrate
/// failures stay unconverted so each caller keeps its own classification.
#[derive(Debug)]
pub enum IngressEntryError {
    AcquisitionTimeout,
    Database(DatabaseError),
    BoundsUnproven,
    Preparation(IngressSubstrateError),
    EpochUnsupported {
        live: ProtocolEpoch,
        supported: ProtocolEpoch,
    },
}

impl From<DatabaseError> for IngressEntryError {
    fn from(error: DatabaseError) -> Self {
        Self::Database(error)
    }
}

impl IngressEntryError {
    /// The substrate's classification of an entry refusal: database errors
    /// lose their diagnostics, and an unproven bound or missing proof row is
    /// a non-retryable database failure. This is a method, not a `From`
    /// impl, so `?` on substrate results elsewhere keeps one inferable
    /// conversion.
    pub fn into_substrate_error(self) -> IngressSubstrateError {
        match self {
            Self::AcquisitionTimeout => IngressSubstrateError::Timeout,
            Self::Database(error) => discard_database_error(error),
            Self::BoundsUnproven => IngressSubstrateError::Database {
                retry_class: DbRetryClass::NotRetryable,
                cause: None,
            },
            Self::Preparation(error) => error,
            Self::EpochUnsupported { .. } => IngressSubstrateError::UnsupportedLiveEpoch,
        }
    }
}

/// A transaction that came through [`begin_ingress_entry`], with the epoch
/// it proved.
///
/// Dropping the value without [`Self::commit`] rolls the transaction back.
pub struct IngressEntryTransaction<'a> {
    transaction: EnteredTransaction<'a>,
    protocol_epoch: ProtocolEpoch,
}

impl<'a> IngressEntryTransaction<'a> {
    /// The protocol epoch proven while only the epoch lock was held.
    pub fn protocol_epoch(&self) -> ProtocolEpoch {
        self.protocol_epoch
    }

    pub fn transaction_mut(&mut self) -> &mut EnteredTransaction<'a> {
        &mut self.transaction
    }

    /// Commit. An error here does not establish that the transaction rolled
    /// back; callers keep their own policy for an unacknowledged commit.
    pub async fn commit(self) -> Result<(), DatabaseError> {
        self.transaction.commit().await
    }
}

/// Begin an ingress correctness transaction.
///
/// On PostgreSQL the statements run in a fixed order: transaction begin,
/// `READ COMMITTED` isolation, the request's explicit timeouts, the attested
/// clamp, then the authority's epoch preparation. Under an attested authority
/// that preparation takes the epoch relation prelock before the physical
/// attestor runs, so no application lock or write can precede either.
///
/// Not an `async fn`: `#[track_caller]` captures the caller's source location
/// as the `site` label of the writer-hold metrics. A wrapper that wants its own
/// caller's label captures a [`TxSite`] the same way and calls
/// [`begin_ingress_entry_at`].
#[track_caller]
pub fn begin_ingress_entry<'a>(
    db: &'a Database,
    request: IngressEntryRequest,
) -> impl Future<Output = Result<IngressEntryTransaction<'a>, IngressEntryError>> + 'a {
    begin_ingress_entry_at(TxSite::caller(), db, request)
}

/// [`begin_ingress_entry`] for a call site captured by a wrapper.
pub async fn begin_ingress_entry_at<'a>(
    site: TxSite,
    db: &'a Database,
    request: IngressEntryRequest,
) -> Result<IngressEntryTransaction<'a>, IngressEntryError> {
    let requested = std::time::Instant::now();
    let entered = enter_ingress_transaction(site, db, request).await;
    record_entry_outcome(requested, &entered);
    entered
}

/// Count one entry attempt and its preparation time, by how it ended.
///
/// The asynchronous entry and a synchronous [`enter_ingress_write_transaction`]
/// report through this one function so their telemetry cannot drift.
pub fn record_entry_outcome<T>(
    requested: std::time::Instant,
    entered: &Result<T, IngressEntryError>,
) {
    let outcome = match entered {
        Ok(_) => IngressEntryOutcome::Entered,
        Err(IngressEntryError::AcquisitionTimeout) => IngressEntryOutcome::AcquisitionTimeout,
        Err(IngressEntryError::Database(_)) => IngressEntryOutcome::Failed,
        Err(IngressEntryError::Preparation(IngressSubstrateError::Timeout)) => {
            IngressEntryOutcome::PreparationTimeout
        }
        Err(IngressEntryError::Preparation(_)) => IngressEntryOutcome::PreparationFailed,
        Err(IngressEntryError::EpochUnsupported { .. }) => IngressEntryOutcome::EpochUnsupported,
        Err(IngressEntryError::BoundsUnproven) => IngressEntryOutcome::Refused,
    };
    record_ingress_entry(
        IngressEntryAuthorityKind::Unattested,
        outcome,
        requested.elapsed(),
    );
}

/// The entry's statements for a transaction a synchronous
/// [`Database::write`](crate::Database::write) closure already holds: lock the
/// live epoch first, then refuse one this binary does not implement. Neither
/// SQLite bound installation nor acquisition happens here; the caller's
/// closure runs between `BEGIN IMMEDIATE` and `COMMIT`.
///
/// Does not report telemetry; the caller reports through
/// [`record_entry_outcome`] with the time it requested the transaction.
pub fn enter_ingress_write_transaction(
    tx: &mut WriteTransaction<'_, '_>,
) -> Result<ProtocolEpoch, IngressEntryError> {
    let protocol_epoch =
        acquire_epoch_lock_first_in_write(tx).map_err(IngressEntryError::Preparation)?;
    check_supported_epoch(protocol_epoch)
}

fn check_supported_epoch(live: ProtocolEpoch) -> Result<ProtocolEpoch, IngressEntryError> {
    let supported = supported_protocol_epoch();
    if live > supported {
        return Err(IngressEntryError::EpochUnsupported { live, supported });
    }
    Ok(live)
}

/// A transaction that one of this module's begin functions opened.
///
/// Repositories that lock or write ingress descendants on a caller's own
/// statements take this type instead of a bare transaction. Only
/// [`begin_ingress_entry`] and [`begin_unattested_raw_writer`] construct it,
/// so such a write cannot be issued on a transaction that was opened
/// directly on a database handle. It dereferences to the transaction for the
/// caller's own statements; dropping it without [`Self::commit`] rolls back.
pub struct EnteredTransaction<'a> {
    transaction: Transaction<'a>,
}

impl<'a> EnteredTransaction<'a> {
    pub async fn commit(self) -> Result<(), DatabaseError> {
        self.transaction.commit().await
    }

    pub async fn rollback(self) -> Result<(), DatabaseError> {
        self.transaction.rollback().await
    }

    /// Execute a statement on this transaction.
    pub async fn execute(
        &mut self,
        sql: &str,
        params: impl crate::IntoParams,
    ) -> Result<u64, DatabaseError> {
        self.transaction.execute(sql, params).await
    }

    /// Run a query on this transaction.
    pub async fn query(
        &mut self,
        sql: &str,
        params: impl crate::IntoParams,
    ) -> Result<crate::Rows, DatabaseError> {
        self.transaction.query(sql, params).await
    }

    /// Wrap a transaction a fixture opened itself, for unit tests that hold
    /// a canonical lock or seed rows from a connection of their own. It
    /// exists only in test builds. Never call from production code.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_fixture_transaction(transaction: Transaction<'a>) -> Self {
        Self { transaction }
    }
}

impl<'a> std::ops::Deref for EnteredTransaction<'a> {
    type Target = Transaction<'a>;

    fn deref(&self) -> &Self::Target {
        &self.transaction
    }
}

impl std::ops::DerefMut for EnteredTransaction<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.transaction
    }
}

/// Begin a scheduler transaction on a handle without physical attestation.
///
/// Stores that schedule work for ingress descendants also run standalone,
/// against a database that has no ingress foundation. On PostgreSQL the
/// transaction therefore probes for `ingress_effect_descendants` under the
/// writer clamp. With the foundation it takes the epoch row lock and
/// installs the epoch proof, keeping the clamp; without it the session's
/// own timeouts are restored and no epoch is read. SQLite only takes its
/// write lock.
#[track_caller]
pub fn begin_unattested_raw_writer(
    db: &Database,
) -> impl Future<Output = Result<EnteredTransaction<'_>, IngressEntryError>> + '_ {
    begin_unattested_raw_writer_at(TxSite::caller(), db)
}

/// [`begin_unattested_raw_writer`] for a call site captured by a wrapper.
pub async fn begin_unattested_raw_writer_at(
    site: TxSite,
    db: &Database,
) -> Result<EnteredTransaction<'_>, IngressEntryError> {
    let tx = db.begin_at(site).await?;
    Ok(EnteredTransaction { transaction: tx })
}

/// Why a guarded store writer could not begin. Nothing was written.
#[derive(Debug, thiserror::Error)]
pub enum GuardedStoreWriterError {
    /// The driver's own failure, kept so the store classifies lock and
    /// statement timeouts the way it does for its other statements.
    #[error(transparent)]
    Database(DatabaseError),
    #[error("the transaction's lock and statement bounds could not be installed")]
    BoundsUnproven,
    /// The live epoch is one this binary does not implement, or the
    /// connection or schema is not the attested one.
    #[error("the transaction could not prove the live protocol epoch")]
    EpochUnproven(#[source] IngressSubstrateError),
}

impl From<IngressEntryError> for GuardedStoreWriterError {
    fn from(error: IngressEntryError) -> Self {
        match error {
            IngressEntryError::Database(error) => Self::Database(error),
            IngressEntryError::BoundsUnproven => Self::BoundsUnproven,
            other => Self::EpochUnproven(other.into_substrate_error()),
        }
    }
}

async fn enter_ingress_transaction<'a>(
    site: TxSite,
    db: &'a Database,
    request: IngressEntryRequest,
) -> Result<IngressEntryTransaction<'a>, IngressEntryError> {
    let acquisition = async {
        match request.acquisition {
            IngressEntryAcquisition::WriterDefault => db.begin_at(site).await,
            IngressEntryAcquisition::Deferred => db.begin_read_at(site).await,
        }
    };
    let mut transaction =
        acquire_within_deadline(request.acquisition_deadline, acquisition).await?;
    if let Some((lock, statement)) = request.explicit_timeouts {
        if !set_local_transaction_timeouts(&mut transaction, lock, statement).await? {
            return Err(IngressEntryError::BoundsUnproven);
        }
    }
    let protocol_epoch = acquire_epoch_lock_first(&mut transaction)
        .await
        .map_err(IngressEntryError::Preparation)?;
    let protocol_epoch = check_supported_epoch(protocol_epoch)?;
    Ok(IngressEntryTransaction {
        transaction: EnteredTransaction { transaction },
        protocol_epoch,
    })
}

/// Begin a store writer with the store's own lock and statement bounds.
#[track_caller]
pub fn begin_guarded_store_writer(
    db: &Database,
    lock_timeout: Duration,
    statement_timeout: Duration,
) -> impl Future<Output = Result<EnteredTransaction<'_>, GuardedStoreWriterError>> + '_ {
    begin_guarded_store_writer_at(TxSite::caller(), db, lock_timeout, statement_timeout)
}

/// [`begin_guarded_store_writer`] for a call site captured by a wrapper.
pub async fn begin_guarded_store_writer_at(
    site: TxSite,
    db: &Database,
    lock_timeout: Duration,
    statement_timeout: Duration,
) -> Result<EnteredTransaction<'_>, GuardedStoreWriterError> {
    let mut entered = begin_unattested_raw_writer_at(site, db).await?;
    if !set_local_transaction_timeouts(&mut entered.transaction, lock_timeout, statement_timeout)
        .await
        .map_err(GuardedStoreWriterError::Database)?
    {
        return Err(GuardedStoreWriterError::BoundsUnproven);
    }
    Ok(entered)
}

/// Bound transaction acquisition, including pool checkout and SQLite's
/// `BEGIN IMMEDIATE`, by the request's deadline. PostgreSQL's transaction
/// timeouts apply only after checkout, so expiry here has its own variant.
pub async fn acquire_within_deadline<'a>(
    deadline: Option<Duration>,
    acquisition: impl std::future::Future<Output = Result<Transaction<'a>, DatabaseError>>,
) -> Result<Transaction<'a>, IngressEntryError> {
    match deadline {
        Some(deadline) => Ok(tokio::time::timeout(deadline, acquisition)
            .await
            .map_err(|_| IngressEntryError::AcquisitionTimeout)??),
        None => Ok(acquisition.await?),
    }
}

/// Begin the pooled receipt writer's transaction on a handle without
/// physical attestation: READ COMMITTED on PostgreSQL, the epoch row lock
/// first, and the epoch proof.
#[track_caller]
pub fn begin_unattested_receipt_writer(
    db: &Database,
) -> impl Future<Output = Result<EnteredTransaction<'_>, IngressSubstrateError>> + '_ {
    begin_unattested_receipt_writer_at(TxSite::caller(), db)
}

/// [`begin_unattested_receipt_writer`] for a call site captured by a wrapper.
pub async fn begin_unattested_receipt_writer_at(
    site: TxSite,
    db: &Database,
) -> Result<EnteredTransaction<'_>, IngressSubstrateError> {
    let mut tx = db.begin_at(site).await.map_err(discard_database_error)?;
    let epoch = acquire_epoch_lock_first(&mut tx).await?;
    if epoch > supported_protocol_epoch() {
        return Err(IngressSubstrateError::UnsupportedLiveEpoch);
    }
    Ok(EnteredTransaction { transaction: tx })
}

/// An alias GC transaction on a handle without physical attestation that
/// has its isolation and the GC's own lock and statement budgets installed
/// but has not yet locked the epoch. The caller may drop it, which rolls
/// back, if its cooperative deadline passed while it was being opened.
pub struct UnprovenGcWriter<'a> {
    transaction: Transaction<'a>,
}

/// Open an alias GC writing transaction on a handle without physical
/// attestation.
#[track_caller]
pub fn open_unattested_gc_writer<'a>(
    db: &'a Database,
    lock_timeout: Duration,
    statement_timeout: Duration,
) -> impl Future<Output = Result<UnprovenGcWriter<'a>, IngressEntryError>> + 'a {
    open_unattested_gc_writer_at(TxSite::caller(), db, lock_timeout, statement_timeout)
}

/// [`open_unattested_gc_writer`] for a call site captured by a wrapper.
pub async fn open_unattested_gc_writer_at<'a>(
    site: TxSite,
    db: &'a Database,
    lock_timeout: Duration,
    statement_timeout: Duration,
) -> Result<UnprovenGcWriter<'a>, IngressEntryError> {
    let mut tx = db.begin_at(site).await?;
    // First statement: PostgreSQL's READ COMMITTED mode is required so every
    // lock and recheck sees the latest committed rows, and so a scan starts
    // from a snapshot taken after the epoch lock.
    if !set_local_transaction_timeouts(&mut tx, lock_timeout, statement_timeout).await? {
        return Err(IngressEntryError::BoundsUnproven);
    }
    Ok(UnprovenGcWriter { transaction: tx })
}

impl<'a> UnprovenGcWriter<'a> {
    /// Lock the live epoch and install its proof.
    ///
    /// GC is an epoch-aware writer: the transaction-bound proof lets its
    /// deletes pass the V1009 guard at epoch >= 1 (a no-op at epoch 0). The
    /// `FOR SHARE` epoch read holds to commit, so a concurrent activation
    /// waits and the proof cannot go stale mid-transaction. The proof only
    /// claims epochs this binary was built for: a future activation past the
    /// supported epoch must fence this GC, not be auto-claimed.
    pub async fn prove_epoch(self) -> Result<EnteredTransaction<'a>, IngressEntryError> {
        let mut tx = self.transaction;
        let live_epoch = match read_live_epoch_for_share(&mut tx).await {
            Ok(epoch) => epoch,
            Err(EpochLockError::Database(error)) => {
                return Err(IngressEntryError::Database(error));
            }
            Err(EpochLockError::MissingRow) => {
                return Err(IngressEntryError::Preparation(
                    IngressSubstrateError::Database {
                        retry_class: DbRetryClass::NotRetryable,
                        cause: None,
                    },
                ));
            }
            Err(EpochLockError::UnsupportedLiveEpoch) => {
                return Err(IngressEntryError::Preparation(
                    IngressSubstrateError::UnsupportedLiveEpoch,
                ));
            }
        };
        let supported = supported_protocol_epoch();
        if live_epoch > supported {
            return Err(IngressEntryError::EpochUnsupported {
                live: live_epoch,
                supported,
            });
        }
        Ok(EnteredTransaction { transaction: tx })
    }
}
