//! Atomic dialect-aware ingress write boundary.
//!
//! A transaction takes locks in the fixed order epoch, exact ownership claim,
//! then fenced child rows such as `sm_sessions`, room archives, and ingress
//! projections. Dropping an uncommitted [`IngressUowTransaction`] rolls it
//! back through [`crate::db::Transaction`].

mod archive_dispatch;
mod delivery_progress;
pub(crate) use archive_dispatch::{
    ArchiveDispatchObligation, ArchiveDispatchRepository, DispatchReadiness, DispatchTarget,
};
pub(crate) use delivery_progress::{DeliveryPolicyDiscardReason, DeliveryProgressRepository};
mod carbon_receipts;
pub(crate) use carbon_receipts::CarbonReceiptRepository;
mod durable_more;
mod effect_descendants;
pub(crate) use effect_descendants::bound_raw_transaction;
pub(crate) use effect_descendants::canonical_nowait_error;
mod error;
pub use effect_descendants::{EffectDeliveryBinding, EffectDescendantRepository};
mod extension_grants;
mod room_observation;
pub(crate) use room_observation::ObserverRetentionBatch;
pub use room_observation::{
    initialize_room_observations, CapturedRoomSource, ObservationWork, RoomObservationRepository,
};
pub use room_observation::{ObservationError, RoomPublication};
mod pending_receipts;
mod policy_discard;
pub(crate) use policy_discard::PolicyDiscardReason;
mod recovery_receipts;
pub(crate) use pending_receipts::PendingReceiptRepository;
mod archive_ordinal;
mod repositories;
mod retry;
pub(crate) use recovery_receipts::{
    PendingNotificationPreparation, PendingNotificationRecovery, RecoveryCompletion,
    RecoveryReceiptRepository,
};
mod send_attempts;
pub(crate) use send_attempts::SendAttemptStatus;
pub use send_attempts::{SendAttemptRepository, SendClaim, SendLease, SendObligation};
mod projections;
pub(crate) use projections::ProjectionRepository;
mod remote_recipients;
pub(crate) use remote_recipients::{RecipientAssertion, RemoteRecipientRepository};
mod settlement;
pub(crate) use settlement::settle_recorded;
mod standalone_receipt_writer;
pub(crate) use standalone_receipt_writer::StandaloneReceiptWriter;

pub use extension_grants::{
    ConfiguredPluginGrants, GrantAssertion, GrantAssertionFailure, GrantSync,
};
pub use repositories::{
    CanonicalMessageRepository, DeliveryEffectRepository, EffectIntentRepository,
    EffectReceiptRepository, ExtensionGrantRepository, FrontierOutcome, InboxRepository,
    MamArchiveRepository, PrincipalAssertion, PrincipalRepository, ReconcileVerdict,
    SmIngressRepository, SmIngressStreamRepository,
};
pub(crate) use retry::is_database_timeout;
pub use retry::{run_with_retry, DatabaseCause, DbRetryClass, RetryExhausted};

pub(crate) async fn candidate_boolean(
    transaction: &mut EnteredTransaction<'_>,
    query: &str,
    params: impl crate::db::IntoParams,
) -> Result<bool, IngressUowError> {
    let mut rows = transaction.query(query, params).await?;
    let row = rows
        .next()
        .await?
        .ok_or(crate::ingress_substrate::IngressSubstrateError::InvalidDefinerApiResult)?;
    let result: bool = row.get(0)?;
    if rows.next().await?.is_some() {
        return Err(
            crate::ingress_substrate::IngressSubstrateError::InvalidDefinerApiResult.into(),
        );
    }
    Ok(result)
}

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

use crate::config::LineageConfig;
use crate::db::{lineage, Database, DatabaseDriver};
use crate::ingress_substrate::{
    begin_ingress_entry_at, set_local_transaction_timeouts, EnteredTransaction,
    IngressEntryAcquisition, IngressEntryRequest, IngressEntryTransaction,
    PreparedAttestedReceiptWriter,
};
use crate::notification_outbox::NotificationClass;
pub(crate) use effect_descendants::begin_raw_ingress_writer;
pub(crate) use error::display_chain;
pub use error::IngressUowError;
use waddle_db::TxSite;
use waddle_xmpp::ingress::ProtocolEpoch;
use waddle_xmpp_core::xep0359::StanzaId;

impl IngressUnitOfWork {
    pub(crate) fn notification_outbox_wake(&self) -> Arc<Notify> {
        Arc::clone(&self.notification_outbox_wake)
    }

    pub(crate) fn database(&self) -> &Database {
        &self.db
    }

    pub(crate) fn standalone_receipt_writer(&self) -> &StandaloneReceiptWriter {
        &self.standalone_receipt_writer
    }

    pub(crate) fn enable_room_observations(&self) {
        self.observations
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Bind the secret that reconstructed room-authored stanzas derive their
    /// XEP-0421 occupant-id from. The first binding stays; the answer is
    /// whether this call set it.
    pub fn bind_occupant_id_secret(
        &self,
        secret: waddle_xmpp::xep::xep0421::OccupantIdSecret,
    ) -> bool {
        self.occupant_id_secret.set(secret).is_ok()
    }

    /// The bound occupant-id secret; `None` before boot binds it.
    pub(crate) fn occupant_id_secret(
        &self,
    ) -> Option<&waddle_xmpp::xep::xep0421::OccupantIdSecret> {
        self.occupant_id_secret.get()
    }

    /// Record that this replica verified its runtime role's privileges on
    /// the host-grant store and its restore fence. Until then every
    /// acceptance for a room an enrolled scope manages is refused. The first
    /// attachment stays until the gate verifies a changed authority again;
    /// the answer is whether this call set it.
    pub fn attach_host_grants(
        &self,
        attachment: crate::permissions::host_grant::HostGrantAttachment,
    ) -> bool {
        self.host_grant_gate.attach(attachment)
    }

    /// The gate that holds this replica's host-grant attachment.
    pub fn host_grant_gate(&self) -> Arc<crate::permissions::host_grant::HostGrantAttachmentGate> {
        Arc::clone(&self.host_grant_gate)
    }

    /// Begin an attested, epoch-proven ingress transaction.
    ///
    /// The epoch lock is deliberately the first locking statement. It remains
    /// held until commit or drop, making the installed GUC proof describe the
    /// exact live epoch observed by this transaction.
    #[track_caller]
    pub fn begin(
        &self,
    ) -> impl Future<Output = Result<IngressUowTransaction<'_>, IngressUowError>> + '_ {
        self.begin_inner(
            TxSite::caller(),
            None,
            IngressEntryAcquisition::WriterDefault,
        )
    }

    /// Bound even the initial epoch lock wait before taking any row locks.
    /// Transaction acquisition, including pool checkout on both backends and
    /// SQLite's `BEGIN IMMEDIATE`, uses the lock bound. PostgreSQL's local
    /// timeouts apply only after checkout; acquisition expiry is also typed.
    #[track_caller]
    pub fn begin_with_timeouts(
        &self,
        lock: Duration,
        statement: Duration,
    ) -> impl Future<Output = Result<IngressUowTransaction<'_>, IngressUowError>> + '_ {
        self.begin_inner(
            TxSite::caller(),
            Some((lock, statement)),
            IngressEntryAcquisition::WriterDefault,
        )
    }

    /// A transaction that only reads, with the same bounds as
    /// [`Self::begin_with_timeouts`]. On SQLite it does not take the
    /// database write lock: SQLite does not queue writers fairly, so a read
    /// that waited for that lock could be starved by a steady stream of
    /// short writers. In WAL mode the read sees every transaction committed
    /// before its first statement. On PostgreSQL it is the same plain begin
    /// as a writer's.
    #[track_caller]
    pub fn begin_read_with_timeouts(
        &self,
        lock: Duration,
        statement: Duration,
    ) -> impl Future<Output = Result<IngressUowTransaction<'_>, IngressUowError>> + '_ {
        self.begin_inner(
            TxSite::caller(),
            Some((lock, statement)),
            IngressEntryAcquisition::Deferred,
        )
    }

    /// Fresh source rediscovery must see parents committed after an earlier
    /// read, even when the pool/server defaults to repeatable-read isolation.
    #[track_caller]
    pub(crate) fn begin_read_committed_with_timeouts(
        &self,
        lock: Duration,
        statement: Duration,
    ) -> impl Future<Output = Result<IngressUowTransaction<'_>, IngressUowError>> + '_ {
        self.begin_inner(
            TxSite::caller(),
            Some((lock, statement)),
            IngressEntryAcquisition::WriterDefault,
        )
    }

    /// `bounds` is `(lock, statement)`: the lock bound is also the deadline
    /// for acquiring the transaction. `site` is the outermost caller's
    /// location, captured by the `#[track_caller]` entry points above.
    async fn begin_inner(
        &self,
        site: TxSite,
        bounds: Option<(Duration, Duration)>,
        acquisition: IngressEntryAcquisition,
    ) -> Result<IngressUowTransaction<'_>, IngressUowError> {
        let mut entry = begin_ingress_entry_at(
            site,
            &self.db,
            IngressEntryRequest {
                acquisition,
                acquisition_deadline: bounds.map(|(lock, _)| lock),
                explicit_timeouts: bounds,
            },
        )
        .await?;

        // A private in-memory SQLite database is ephemeral by the server's own
        // lineage classification (nothing survives the process, so there is
        // no lineage row to attest); every durable database must attest.
        let lineage = if self.db.is_in_memory_sqlite() {
            IngressLineage::Ephemeral
        } else {
            let verified = lineage::verify_in_transaction(entry.transaction_mut(), &self.lineage)
                .await
                .map_err(IngressUowError::Lineage)?;
            IngressLineage::Attested(verified)
        };

        Ok(IngressUowTransaction {
            notification_outbox_wake: self.notification_outbox_wake(),
            observations: self.observations.load(std::sync::atomic::Ordering::Acquire),
            entry,
            lineage,
            host_grant_gate: Arc::clone(&self.host_grant_gate),
            recorded_notification_candidates: Vec::new(),
        })
    }

    /// Open against the supplied database admission lane.
    ///
    /// A full `Database` handle retains its main lane even when it also owns
    /// a reserved ingress lane. Only the attested `IngressAuthority` assembly
    /// path accepts that reserved lane; direct UoWs continue to use whichever
    /// admission class their supplied handle represents.
    pub fn open(db: Database, lineage: LineageConfig) -> Result<Self, IngressUowError> {
        let db = Arc::new(db);
        let standalone_receipt_writer = StandaloneReceiptWriter::from_shared(Arc::clone(&db));
        Ok(Self {
            notification_outbox_wake: Arc::new(Notify::new()),
            observations: Default::default(),
            db,
            standalone_receipt_writer,
            lineage,
            host_grant_gate: Default::default(),
            occupant_id_secret: Default::default(),
            delivery_stop: None,
        })
    }

    /// A unit of work on another tenant's database (ADR-0022) that shares
    /// this one's process-wide parts: the lineage it attests against, the
    /// notification outbox wake, the host-grant gate, the occupant-id secret
    /// and whether room observation is enabled. A binding made on this one
    /// later reaches it too. Its own is its receipt writer.
    pub(crate) fn sharing_process_parts(&self, db: Database) -> Self {
        let db = Arc::new(db);
        let standalone_receipt_writer = StandaloneReceiptWriter::from_shared(Arc::clone(&db));
        Self {
            notification_outbox_wake: Arc::clone(&self.notification_outbox_wake),
            observations: Arc::clone(&self.observations),
            db,
            standalone_receipt_writer,
            lineage: self.lineage.clone(),
            host_grant_gate: Arc::clone(&self.host_grant_gate),
            occupant_id_secret: Arc::clone(&self.occupant_id_secret),
            delivery_stop: None,
        }
    }

    /// Stamp the token that stops live delivery of the authority this unit
    /// of work belongs to; every clone carries it to the effects it executes.
    pub(crate) fn with_delivery_stop(mut self, stop: tokio_util::sync::CancellationToken) -> Self {
        self.delivery_stop = Some(stop);
        self
    }

    /// The live-delivery stop token of the authority this unit of work
    /// belongs to; `None` for a unit of work no authority owns.
    pub(crate) fn delivery_stop(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.delivery_stop.clone()
    }
}

/// The lineage attestation an ingress transaction runs under.
#[derive(Debug, Clone)]
pub enum IngressLineage {
    /// A durable database whose lineage row verified against this deployment.
    Attested(lineage::AttestedLineage),
    /// A private in-memory SQLite database: nothing outlives the process and
    /// no lineage row exists to attest.
    Ephemeral,
}

/// An ingress transaction carrying the locked epoch and verified lineage.
///
/// There is intentionally no rollback method: dropping this value without
/// [`Self::commit`] rolls back the underlying database transaction.
pub struct IngressUowTransaction<'a> {
    notification_outbox_wake: Arc<Notify>,
    observations: bool,
    /// Emit candidate hand-offs only after the owning transaction commits.
    recorded_notification_candidates: Vec<(StanzaId, NotificationClass)>,
    /// The transaction as the typed ingress entry returned it: the proven
    /// epoch and, on an attested pool, the receipt-writer evidence captured
    /// while only the epoch relation prelock was held. Receipt operations
    /// must never re-prelock after an application row lock has been acquired.
    /// Only the entry constructs this value, so no unit-of-work transaction
    /// exists around a transaction that bypassed it.
    entry: IngressEntryTransaction<'a>,
    lineage: IngressLineage,
    /// Shared with the unit of work; see its field of the same name.
    /// Shared with the unit of work; see its field of the same name.
    host_grant_gate: Arc<crate::permissions::host_grant::HostGrantAttachmentGate>,
}

impl<'a> IngressUowTransaction<'a> {
    /// The protocol epoch locked at transaction start.
    pub fn protocol_epoch(&self) -> ProtocolEpoch {
        self.entry.protocol_epoch()
    }

    /// The lineage attestation verified on this same transaction.
    pub fn lineage(&self) -> &IngressLineage {
        &self.lineage
    }

    /// What this replica established about the host-grant store, if it
    /// has.
    pub(crate) fn host_grant_attachment(
        &self,
    ) -> Option<crate::permissions::host_grant::HostGrantAttachment> {
        self.host_grant_gate.current()
    }

    pub(crate) fn receipt_schema(&self) -> Option<&str> {
        self.entry
            .prepared()
            .map(PreparedAttestedReceiptWriter::schema)
    }

    /// Test-only source-alias fixture access; not a runtime repository API.
    #[cfg(test)]
    pub(crate) fn source_alias_parts_for_fixture(
        &mut self,
    ) -> (
        &mut EnteredTransaction<'a>,
        Option<&PreparedAttestedReceiptWriter>,
    ) {
        self.prepared_parts()
    }

    /// Keep the prepared identity and its transaction together when ingress
    /// repositories choose their schema-qualified PostgreSQL statements.
    fn prepared_parts(
        &mut self,
    ) -> (
        &mut EnteredTransaction<'a>,
        Option<&PreparedAttestedReceiptWriter>,
    ) {
        self.entry.parts_mut()
    }

    pub(crate) fn room_observers_enabled(&self) -> bool {
        self.observations
    }

    /// Commit all ingress and related durable writes atomically.
    pub async fn commit(self) -> Result<(), IngressUowError> {
        self.entry.commit().await?;
        for (stanza_id, notification_class) in self.recorded_notification_candidates {
            if notification_class == NotificationClass::Call {
                self.notification_outbox_wake.notify_one();
            }
            tracing::info!(
                stanza_id = stanza_id.id.as_str(),
                notification_class = notification_class.as_db_value(),
                "notification candidate recorded"
            );
        }
        Ok(())
    }

    /// Raw SQL remains confined to ingress repositories so callers cannot
    /// bypass the epoch, lineage, and claim-fencing invariants.
    pub(crate) fn transaction_mut(&mut self) -> &mut EnteredTransaction<'a> {
        self.entry.transaction_mut()
    }

    /// Install per-transaction PostgreSQL timeout bounds without exposing raw
    /// SQL to ingress callers.
    pub async fn set_local_timeouts(
        &mut self,
        lock_timeout_ms: u64,
        statement_timeout_ms: u64,
    ) -> Result<(), IngressUowError> {
        if self.entry.transaction_mut().driver() == DatabaseDriver::Sqlite {
            return Ok(());
        }
        if set_local_transaction_timeouts(
            self.entry.transaction_mut(),
            Duration::from_millis(lock_timeout_ms),
            Duration::from_millis(statement_timeout_ms),
        )
        .await?
        {
            Ok(())
        } else {
            Err(IngressUowError::EpochProofMissing)
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod lock_timeout_tests;

#[cfg(test)]
mod raw_writer_tests;

/// Dialect-aware factory for ingress transactions bound to one lineage policy.
#[derive(Clone)]
pub struct IngressUnitOfWork {
    /// Local scheduling hint shared by every transaction from this authority.
    notification_outbox_wake: Arc<Notify>,
    observations: std::sync::Arc<std::sync::atomic::AtomicBool>,
    db: Arc<Database>,
    standalone_receipt_writer: StandaloneReceiptWriter,
    lineage: LineageConfig,
    /// Set once a transaction has seen the host-grant relations on an
    /// unattested PostgreSQL handle, so later transactions do not look for
    /// them again. Shared by every clone.
    /// What this replica established about the host-grant store; empty
    /// until [`Self::attach_host_grants`]. A room an enrolled scope manages
    /// is admitted only while it holds an attachment. Shared by every clone.
    host_grant_gate: Arc<crate::permissions::host_grant::HostGrantAttachmentGate>,
    /// The deployment secret room-authored stanzas derive their XEP-0421
    /// occupant-id from. Bound once at boot; invitation reconstruction
    /// refuses to run until it is, so a stanza is never rebuilt without the
    /// `<occupant-id/>` the live relay stamped. Shared by every clone.
    occupant_id_secret: Arc<std::sync::OnceLock<waddle_xmpp::xep::xep0421::OccupantIdSecret>>,
    /// The force-stop token of the authority that owns this unit of work,
    /// which stops the live deliveries its executions hand to sockets.
    delivery_stop: Option<tokio_util::sync::CancellationToken>,
}
