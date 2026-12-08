//! Implementation behind the parent module facade.

use super::commit;
use super::execute;
use super::frame_receipt_retry;
use super::gc;
use super::receipt_custody;
use super::CancellationToken;
use super::DeliveryExecutionContext;
use super::Deps;
use super::Duration;
use super::ExecutionReport;
use super::HashMap;
use super::ImmediateSink;
use super::IngressStreamIdentity;
use super::IngressSubmission;
use super::RecoveryBinding;
use super::RecoveryEnvironment;
use super::SmSessionId;
use super::{AliasOutcomeClass, IngressDecision, IngressDecisionClass};
use super::{Arc, StdMutex, Weak};
use super::{Database, DatabaseError};
use super::{IngressConfig, IngressConfigError, LineageConfig};
use super::{IngressUnitOfWork, IngressUowError, SmIngressRepository, SmIngressStreamRepository};
use super::{Mutex, RwLock};
use super::{SmIngressId, WireHandledCount};
use crate::db::WriteTransaction;
use crate::ingress_uow::Settle;

#[derive(Debug, thiserror::Error)]
pub enum IngressStartupError {
    #[error(transparent)]
    Config(#[from] IngressConfigError),
    #[error("failed to open the dedicated ingress pool")]
    Pool(#[source] DatabaseError),
    #[error("receipt continuation fatal fence was already bound")]
    ReceiptFenceAlreadyBound,
    #[error(transparent)]
    UnitOfWork(#[from] IngressUowError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressRetirementOutcome {
    Deleted,
    DeferredClaim,
    StreamMissing,
}

pub(in crate::ingress) const RETIREMENT_BATCH_SIZE: u32 = 256;

/// What one committed retirement page did to its stream.
enum RetirementPage {
    /// The stream had no row.
    Missing,
    /// A page of references was retired; `finished` when it was the last and
    /// the stream's row went with it.
    Retired { finished: bool },
}

/// One bounded page of a stream's retirement as one write command.
fn retire_stream_page(
    tx: &mut WriteTransaction<'_, '_>,
    stream_id: &SmSessionId,
) -> Result<Settle<RetirementPage>, IngressUowError> {
    let Some(id) = SmIngressStreamRepository::lookup_unclaimed_in_write(tx, stream_id)? else {
        return Ok(Settle::Commit(RetirementPage::Missing));
    };
    let refs = SmIngressRepository::refs_for_stream_batch_in_write(tx, id, RETIREMENT_BATCH_SIZE)?;
    // The stream is locked, so a short page contains all remaining refs.
    let finished = refs.len() < RETIREMENT_BATCH_SIZE as usize;
    let mut keys: Vec<_> = refs.iter().map(|(_, key)| *key).collect();
    // Different streams can reference the same canonical keys in
    // opposite ordinal order. Lock each bounded page in UUID order.
    keys.sort_unstable_by_key(waddle_xmpp::ingress::MessageKey::to_storage);
    keys.dedup();
    for key in keys {
        execute::terminalize_if_complete_in_write(
            tx,
            key,
            DeliveryExecutionContext::StreamRetirement.into(),
        )?;
    }
    for (ordinal, _) in refs {
        SmIngressRepository::delete_stream_ref_in_write(tx, id, ordinal)?;
    }
    if finished {
        SmIngressStreamRepository::delete_unclaimed_in_write(tx, stream_id)?;
    }
    Ok(Settle::Commit(RetirementPage::Retired { finished }))
}

/// How long a resume waits for an enrollment or retirement of its stream on
/// this node to finish before it reads the checkpoint.
const RESUME_CHECKPOINT_STREAM_WAIT: Duration = Duration::from_secs(1);

/// Boot-owned handle. Shutdown blocks new work and joins admitted operations and GC.
pub struct IngressAuthority {
    /// The process's room observers, shared with every tenant authority
    /// derived from this one.
    pub(in crate::ingress) observers:
        Arc<std::sync::OnceLock<Arc<crate::room_observation::RoomObservationActors>>>,
    /// Whether this authority's drain stops the observers: only the
    /// deployment's does, as they serve every tenant.
    pub(in crate::ingress) owns_observers: bool,
    pub(in crate::ingress) database: Database,
    pub(in crate::ingress) uow: IngressUnitOfWork,
    pub(in crate::ingress) config: IngressConfig,
    pub(in crate::ingress) gc: gc::RetentionGcCoordinator,
    pub(in crate::ingress) recovery: RecoveryBinding,
    pub(in crate::ingress) cancellation: CancellationToken,
    pub(in crate::ingress) force_stop: CancellationToken,
    pub(in crate::ingress) gc_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    pub(in crate::ingress) admission: Arc<RwLock<bool>>,
    pub(in crate::ingress) executing: RwLock<bool>,
    pub(in crate::ingress) streams: StdMutex<HashMap<SmSessionId, Weak<RwLock<()>>>>,
    pub(in crate::ingress) retirement_cursor: Mutex<Option<SmSessionId>>,
    pub(in crate::ingress) frame_receipt_retries:
        StdMutex<frame_receipt_retry::FrameReceiptRetries>,
    pub(in crate::ingress) receipt_custody: receipt_custody::ReceiptCustody,
    /// Test-only: fires when a commit is about to wait for its stream lock.
    #[cfg(test)]
    pub(in crate::ingress) stream_wait_observer: StdMutex<Option<Arc<tokio::sync::Notify>>>,
    #[cfg(test)]
    pub(in crate::ingress) retirement_batch_gate: StdMutex<Option<Arc<tokio::sync::Notify>>>,
}

impl IngressAuthority {
    /// Let this authority admit rooms that enrolled host-grant scopes
    /// manage: the replica verified its runtime role's privileges on the
    /// grant store. Without an attachment every acceptance for such a room
    /// is refused. The first attachment stays; the answer is whether this
    /// call set it.
    pub fn attach_host_grants(
        &self,
        attachment: crate::permissions::host_grant::HostGrantAttachment,
    ) -> bool {
        self.uow.attach_host_grants(attachment)
    }

    /// The gate that holds this authority's host-grant attachment, and
    /// verifies it again when an acceptance finds the authority changed.
    pub fn host_grant_gate(
        &self,
    ) -> std::sync::Arc<crate::permissions::host_grant::HostGrantAttachmentGate> {
        self.uow.host_grant_gate()
    }

    /// The unit of work this authority's transactions open on.
    pub(crate) fn unit_of_work(&self) -> &IngressUnitOfWork {
        &self.uow
    }

    pub(crate) fn notification_outbox_wake(&self) -> Arc<tokio::sync::Notify> {
        self.uow.notification_outbox_wake()
    }

    pub(crate) fn bind_receipt_fatal_fence(
        &self,
        fatal_fence: CancellationToken,
    ) -> Result<(), IngressStartupError> {
        if self.receipt_custody.bind_fatal_fence(fatal_fence) {
            Ok(())
        } else {
            Err(IngressStartupError::ReceiptFenceAlreadyBound)
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn receipt_custody_test_probe(
        &self,
        message: waddle_xmpp::ingress::MessageKey,
        lose_ack: bool,
    ) -> Arc<super::ReceiptCustodyProbe> {
        self.receipt_custody.test_probe(message, lose_ack)
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn receipt_custody_test_capacity(&self, batches: usize, receipts: usize) {
        self.receipt_custody.test_capacity(batches, receipts);
    }

    pub(crate) fn bind_room_observers(
        &self,
        actors: Arc<crate::room_observation::RoomObservationActors>,
    ) {
        let _ = self.observers.set(actors);
        self.uow.enable_room_observations();
    }

    pub(crate) fn room_observers(
        &self,
    ) -> Option<&Arc<crate::room_observation::RoomObservationActors>> {
        self.observers.get()
    }

    /// Run `command` as one writer command of the observation store, waiting
    /// at most 100 ms for the writer.
    #[track_caller]
    pub(crate) fn observation_write<T, F>(
        &self,
        command: F,
    ) -> impl std::future::Future<Output = Result<T, IngressUowError>> + '_
    where
        T: Send + 'static,
        F: FnOnce(
                &mut crate::ingress_uow::IngressWrite<'_, '_, '_>,
            ) -> Result<crate::ingress_uow::Settle<T>, IngressUowError>
            + Send
            + 'static,
    {
        self.uow.write_command(Duration::from_millis(100), command)
    }

    /// A transaction for observation reads, which does not wait for the writer.
    #[track_caller]
    pub(crate) fn observation_read(
        &self,
    ) -> impl std::future::Future<
        Output = Result<crate::ingress_uow::IngressUowTransaction<'_>, IngressUowError>,
    > + '_ {
        self.uow
            .begin_read_with_timeouts(Duration::from_millis(100), Duration::from_millis(250))
    }

    pub(crate) fn observation_cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    /// Resolve a provider's configured room authority without minting a grant.
    pub(crate) async fn active_extension_room_grant(
        &self,
        tenant: &jid::DomainPart,
        plugin: &waddle_extensions::PluginId,
        room: &jid::BareJid,
    ) -> Result<Option<waddle_xmpp::auth::ExtensionGrantRef>, IngressUowError> {
        let mut transaction = self.uow.begin_read().await?;
        let grant = crate::ingress_uow::ExtensionGrantRepository::active_room_grant(
            &mut transaction,
            tenant,
            plugin,
            room,
        )
        .await?;
        transaction.commit().await?;
        Ok(grant)
    }

    /// Resolve configured authority in a short transaction before host planning.
    pub(crate) async fn active_extension_send_grant(
        &self,
        tenant: &jid::DomainPart,
        plugin: &waddle_extensions::PluginId,
    ) -> Result<Option<waddle_xmpp::auth::ExtensionGrantRef>, IngressUowError> {
        let mut transaction = self.uow.begin_read().await?;
        let grant = crate::ingress_uow::ExtensionGrantRepository::active_send_grant(
            &mut transaction,
            tenant,
            plugin,
        )
        .await?;
        transaction.commit().await?;
        Ok(grant)
    }

    /// Request a bounded maintenance pass.
    pub fn trigger_maintenance(&self) {
        self.gc.trigger();
    }

    /// Bind the secret room-authored stanzas derive their XEP-0421 occupant-id
    /// from, so reconstructed invitations equal the ones the room relayed.
    pub fn bind_occupant_id_secret(
        &self,
        secret: waddle_xmpp::xep::xep0421::OccupantIdSecret,
    ) -> bool {
        self.uow.bind_occupant_id_secret(secret)
    }

    /// Bind the boot-created environment without retaining the WebSocket state.
    pub fn bind_recovery_environment(&self, environment: Weak<dyn RecoveryEnvironment>) {
        self.recovery.bind(environment);
    }

    async fn finish_startup(
        config: IngressConfig,
        database: Database,
        lineage: LineageConfig,
    ) -> Result<Self, IngressStartupError> {
        let force_stop = CancellationToken::new();
        let uow = IngressUnitOfWork::open(database.clone(), lineage)?
            .with_delivery_stop(force_stop.clone());
        // Probe the epoch and lineage before publishing a usable authority. A
        // lineage attestation failure is not fatal at boot: the readiness gate
        // holds the node unready and every ingress transaction keeps failing
        // closed with a typed lineage error until the operator resolves it.
        match uow
            .write_command(Duration::from_millis(100), |_| Ok(Settle::Commit(())))
            .await
        {
            Ok(()) => {}
            Err(IngressUowError::Lineage(error)) => {
                tracing::warn!(
                    %error,
                    "ingress authority boots unattested; transactions fail closed until lineage verifies"
                );
            }
            Err(error) => return Err(error.into()),
        }
        let recovery = RecoveryBinding::default();
        let gc = gc::RetentionGcCoordinator::new(database.clone(), uow.clone(), recovery.clone());
        let cancellation = CancellationToken::new();
        let admission = Arc::new(RwLock::new(true));
        let receipt_custody = receipt_custody::ReceiptCustody::new(
            uow.standalone_receipt_writer().clone(),
            Arc::clone(&admission),
            force_stop.clone(),
        );
        let gc_task = tokio::spawn(gc::run_retention_gc_coordinator(
            gc.clone(),
            cancellation.clone(),
            force_stop.clone(),
        ));
        Ok(Self {
            observers: Arc::default(),
            owns_observers: true,
            database,
            uow,
            config,
            gc,
            recovery,
            cancellation,
            force_stop,
            gc_task: Mutex::new(Some(gc_task)),
            admission,
            executing: RwLock::new(true),
            receipt_custody,
            streams: StdMutex::new(HashMap::new()),
            #[cfg(test)]
            stream_wait_observer: StdMutex::new(None),
            #[cfg(test)]
            retirement_batch_gate: StdMutex::new(None),
            retirement_cursor: Mutex::new(None),
            frame_receipt_retries: StdMutex::new(
                frame_receipt_retry::FrameReceiptRetries::default(),
            ),
        })
    }

    /// Real database-backed fixture, enrolled through the production lineage repository.
    /// Fixtures share a fixed deployment UUID so reusing a test pool re-attests its row.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn for_test(database: Database) -> Self {
        let lineage = super::test_lineage_config();
        crate::db::lineage::enroll(&database, &lineage)
            .await
            .expect("enroll test ingress lineage");
        Self::fixture_without_gc(database, lineage)
    }

    /// Assemble the real executor over an existing lineage without starting
    /// GC. Dark pinned receipt fixtures must keep owner-side mutators quiescent.
    #[cfg(feature = "test-support")]
    pub(crate) fn for_pinned_receipt_test(database: Database, lineage: LineageConfig) -> Self {
        Self::fixture_without_gc(database, lineage)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn fixture_without_gc(database: Database, lineage: LineageConfig) -> Self {
        let force_stop = CancellationToken::new();
        let uow = IngressUnitOfWork::open(database.clone(), lineage)
            .expect("open test ingress unit of work")
            .with_delivery_stop(force_stop.clone());
        let recovery = RecoveryBinding::default();
        let admission = Arc::new(RwLock::new(true));
        let receipt_custody = receipt_custody::ReceiptCustody::new(
            uow.standalone_receipt_writer().clone(),
            Arc::clone(&admission),
            force_stop.clone(),
        );
        Self {
            observers: Arc::default(),
            owns_observers: true,
            gc: gc::RetentionGcCoordinator::new(database.clone(), uow.clone(), recovery.clone()),
            recovery,
            database,
            uow,
            config: IngressConfig::default(),
            cancellation: CancellationToken::new(),
            force_stop,
            gc_task: Mutex::new(None),
            admission,
            executing: RwLock::new(true),
            receipt_custody,
            streams: StdMutex::new(HashMap::new()),
            #[cfg(test)]
            stream_wait_observer: StdMutex::new(None),
            #[cfg(test)]
            retirement_batch_gate: StdMutex::new(None),
            retirement_cursor: Mutex::new(None),
            frame_receipt_retries: StdMutex::new(
                frame_receipt_retry::FrameReceiptRetries::default(),
            ),
        }
    }

    pub(in crate::ingress) fn stream_activity(&self, stream_id: &SmSessionId) -> Arc<RwLock<()>> {
        let mut streams = self
            .streams
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        streams.retain(|_, activity| activity.strong_count() > 0);
        if let Some(activity) = streams.get(stream_id).and_then(Weak::upgrade) {
            return activity;
        }
        let activity = Arc::new(RwLock::new(()));
        streams.insert(stream_id.clone(), Arc::downgrade(&activity));
        activity
    }

    #[cfg(test)]
    pub(crate) async fn hold_test_commit(
        &self,
        stream_id: &SmSessionId,
    ) -> (
        tokio::sync::RwLockReadGuard<'_, bool>,
        tokio::sync::OwnedRwLockReadGuard<()>,
    ) {
        (
            self.admission.read().await,
            self.stream_activity(stream_id).read_owned().await,
        )
    }

    #[cfg(test)]
    pub(crate) async fn block_test_stream(
        &self,
        stream_id: &SmSessionId,
    ) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.stream_activity(stream_id).write_owned().await
    }

    /// Test-only: returns a notifier that fires when a commit starts waiting
    /// for a stream lock, so tests pause time only once the wait is real.
    #[cfg(test)]
    pub(crate) fn observe_stream_wait(&self) -> Arc<tokio::sync::Notify> {
        let observer = Arc::new(tokio::sync::Notify::new());
        *self
            .stream_wait_observer
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison) = Some(observer.clone());
        observer
    }

    pub async fn wait_for_stream_idle(&self, stream_id: &SmSessionId, budget: Duration) -> bool {
        tokio::time::timeout(budget, self.stream_activity(stream_id).write_owned())
            .await
            .is_ok()
    }

    pub async fn enroll_stream(
        &self,
        stream_id: &SmSessionId,
    ) -> Result<SmIngressId, IngressUowError> {
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        let _stream_guard = self.stream_activity(stream_id).write_owned().await;
        let stream_id = stream_id.clone();
        self.uow
            .write_command(Duration::from_millis(100), move |write| {
                SmIngressStreamRepository::mint_in_write(write.transaction_mut(), &stream_id)
                    .map(Settle::Commit)
            })
            .await
    }

    pub async fn lookup_stream(
        &self,
        stream_id: &SmSessionId,
    ) -> Result<Option<SmIngressId>, IngressUowError> {
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        // A read: it does not wait for the writer.
        let mut transaction = self
            .uow
            .begin_read_with_timeouts(Duration::from_millis(100), Duration::from_millis(250))
            .await?;
        let id = SmIngressStreamRepository::lookup_unclaimed(&mut transaction, stream_id).await?;
        transaction.commit().await?;
        Ok(id)
    }

    /// Rotate through durable retirement candidates without retaining a work queue.
    pub async fn next_retirement_candidates(&self) -> Result<Vec<SmSessionId>, IngressUowError> {
        const PAGE_SIZE: u32 = 64;
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        let mut cursor = self.retirement_cursor.lock().await;
        // A read: it does not wait for the writer.
        let mut transaction = self
            .uow
            .begin_read_with_timeouts(Duration::from_millis(100), Duration::from_millis(250))
            .await?;
        let mut streams = SmIngressStreamRepository::retirement_candidates(
            &mut transaction,
            cursor.as_ref(),
            PAGE_SIZE,
        )
        .await?;
        if streams.is_empty() && cursor.is_some() {
            streams =
                SmIngressStreamRepository::retirement_candidates(&mut transaction, None, PAGE_SIZE)
                    .await?;
        }
        transaction.commit().await?;
        if streams.is_empty() {
            *cursor = None;
        }
        Ok(streams)
    }

    /// Advance immediately before attempting a candidate, never past an unattempted row.
    /// A cancelled attempt remains durable and will be retried after the cursor wraps.
    pub async fn mark_retirement_candidate_attempted(&self, stream: &SmSessionId) {
        *self.retirement_cursor.lock().await = Some(stream.clone());
    }

    pub async fn forget_stream(
        &self,
        stream_id: &SmSessionId,
    ) -> Result<IngressRetirementOutcome, IngressUowError> {
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        let _stream_guard = self.stream_activity(stream_id).write_owned().await;
        loop {
            let stream = stream_id.clone();
            let page = self
                .uow
                .write_command(Duration::from_millis(100), move |write| {
                    retire_stream_page(write.transaction_mut(), &stream)
                })
                .await?;
            let RetirementPage::Retired { finished } = page else {
                return Ok(IngressRetirementOutcome::StreamMissing);
            };
            self.gc.trigger();
            if finished {
                return Ok(IngressRetirementOutcome::Deleted);
            }
            #[cfg(test)]
            self.wait_after_retirement_batch().await;
        }
    }

    #[cfg(test)]
    pub(in crate::ingress) async fn wait_after_retirement_batch(&self) {
        let gate = self
            .retirement_batch_gate
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
            .clone();
        if let Some(gate) = gate {
            gate.notify_one();
            std::future::pending::<()>().await;
        }
    }

    pub async fn commit(&self, submission: &IngressSubmission) -> IngressDecision {
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return super::non_advancing(IngressDecisionClass::Storage);
        }
        self.commit_admitted(submission).await
    }

    /// Caller retains admission for the entire operation.
    pub(in crate::ingress) async fn commit_admitted(
        &self,
        submission: &IngressSubmission,
    ) -> IngressDecision {
        let _stream_guard = match &submission.identity {
            IngressStreamIdentity::Resumable { stream_id, .. } => {
                let activity = self.stream_activity(stream_id);
                #[cfg(test)]
                if let Some(observer) = self
                    .stream_wait_observer
                    .lock()
                    .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
                    .as_ref()
                {
                    observer.notify_one();
                }
                Some(activity.read_owned().await)
            }
            _ => None,
        };
        match commit::commit_submission(&self.uow, submission, self.config.retry_attempts).await {
            Ok(decision) => {
                self.gc.trigger();
                decision
            }
            Err(failure) => non_advancing(failure.class()),
        }
    }

    pub async fn execute(
        &self,
        decision: &IngressDecision,
        sink: &ImmediateSink,
        deps: &Deps<'_>,
    ) -> ExecutionReport {
        // This separate gate lets graceful drain wait for existing executors
        // to transfer their proofs before it closes the receipt queue. A new
        // or recursive execution fails immediately if drain is queued.
        let Ok(executing) = self.executing.try_read() else {
            return ExecutionReport::new(deps.delivery_execution_context.into());
        };
        if !*executing || self.cancellation.is_cancelled() {
            return ExecutionReport::new(deps.delivery_execution_context.into());
        }
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return ExecutionReport::new(deps.delivery_execution_context.into());
        }
        let mut execution_deps = deps.clone();
        execution_deps.ingress_delivery_stop = Some(self.force_stop.clone());
        // A missing lifecycle fence keeps the existing path.
        if !self.receipt_custody.has_fatal_fence() {
            return execute::execute_effects_with_writer(
                &self.uow,
                &self.database,
                self.uow.standalone_receipt_writer(),
                decision,
                sink,
                &execution_deps,
                Duration::from_secs(5),
            )
            .await;
        }
        execute::execute_admitted_effects(
            &self.uow,
            self.uow.standalone_receipt_writer(),
            decision,
            sink,
            &execution_deps,
            Duration::from_secs(5),
            &self.receipt_custody,
        )
        .await
    }

    /// Confirm all report frames only after the transport has successfully written them.
    pub async fn complete_frame_obligations(
        &self,
        report: &mut ExecutionReport,
    ) -> Result<bool, execute::ExecutionPersistenceFailure> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let admission = self.admission.read().await;
            if self.cancellation.is_cancelled() || !*admission {
                return Err(IngressUowError::AuthorityStopped.into());
            }
            report
                .complete_frame_obligations_with_writer(
                    &self.uow,
                    self.uow.standalone_receipt_writer(),
                    Duration::from_secs(5),
                )
                .await
        })
        .await
        .map_err(|_| execute::ExecutionPersistenceFailure::BudgetExhausted)?
    }

    pub async fn flush_checkpoint(
        &self,
        stream: SmIngressId,
        h: WireHandledCount,
    ) -> Result<(), IngressUowError> {
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        self.uow
            .write_command(Duration::from_millis(100), move |write| {
                SmIngressStreamRepository::flush_checkpoint_in_write(
                    write.transaction_mut(),
                    stream,
                    h,
                )
                .map(Settle::Commit)
            })
            .await
    }

    pub async fn load_resume_checkpoint(
        &self,
        stream_id: &SmSessionId,
    ) -> Result<Option<WireHandledCount>, IngressUowError> {
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        // An enrollment or retirement of this stream on this node holds the
        // stream exclusively, so the read below observes its outcome.
        let _stream_guard = tokio::time::timeout(
            RESUME_CHECKPOINT_STREAM_WAIT,
            self.stream_activity(stream_id).read_owned(),
        )
        .await
        .map_err(|_| IngressUowError::Timeout)?;
        // A read transaction: on SQLite it does not wait for the database
        // write lock, which SQLite does not hand out in arrival order, so a
        // steady stream of short delivery writers could keep a resume from
        // it past any bound. The read sees every checkpoint committed before
        // it starts. A checkpoint is flushed only when the connection answers
        // an `<r/>`, so the stored value already trails the stanzas ingress
        // has handled, and a resume that reads it just before a concurrent
        // flush commits is the same as one that arrives before that `<r/>`.
        let mut transaction = self
            .uow
            .begin_read_with_timeouts(Duration::from_millis(100), Duration::from_millis(250))
            .await?;
        let checkpoint =
            match SmIngressStreamRepository::lookup_unclaimed(&mut transaction, stream_id).await? {
                Some(id) => {
                    SmIngressStreamRepository::load_stream_checkpoint(&mut transaction, id).await?
                }
                None => None,
            };
        transaction.commit().await?;
        Ok(checkpoint)
    }

    pub async fn drain_and_join(&self, budget: Duration) -> bool {
        self.cancellation.cancel();
        let drained = tokio::time::timeout(budget, async {
            *self.executing.write().await = false;
            self.receipt_custody.close();
            let receipts_drained = self.receipt_custody.join().await;
            let receipt_task = self
                .frame_receipt_retries
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
                .task
                .take();
            if let Some(task) = receipt_task {
                if task.await.is_err() {
                    return false;
                }
            }
            if let Some(observers) = self.room_observers().filter(|_| self.owns_observers) {
                observers.join().await;
            }
            *self.admission.write().await = false;
            let mut task = self.gc_task.lock().await;
            if let Some(handle) = task.as_mut() {
                if handle.await.is_err() {
                    return false;
                }
            }
            task.take();
            receipts_drained
        })
        .await;
        if let Ok(result) = drained {
            return result;
        }
        self.force_stop.cancel();
        false
    }

    pub async fn try_new(
        config: IngressConfig,
        database: Database,
        lineage: LineageConfig,
    ) -> Result<Self, IngressStartupError> {
        config.validate()?;
        Self::finish_startup(config, database, lineage).await
    }

    /// The authority of a tenant whose stanzas commit to its own database
    /// (ADR-0022), derived from this, the deployment's authority.
    ///
    /// The tenant's database is open and its lineage verified, so no startup
    /// probe runs here; every transaction still attests against this
    /// authority's lineage and fails closed until it verifies. It owns its
    /// journal, its stream fences, its receipt custody and its maintenance
    /// task (retention, recovery and repair of its rows), which starts now
    /// on the current Tokio runtime. What is process-wide is shared with
    /// this authority, so a binding made on either reaches both: the
    /// recovery environment, the occupant-id secret, the host-grant gate,
    /// the notification outbox wake, the node fatal fence and the room
    /// observers, whose lifetime stays this authority's. Derived from a
    /// drained authority it is born drained.
    pub(crate) fn for_tenant(&self, database: Database) -> Self {
        let force_stop = CancellationToken::new();
        let uow = self
            .uow
            .sharing_process_parts(database.clone())
            .with_delivery_stop(force_stop.clone());
        let recovery = self.recovery.clone();
        let gc = gc::RetentionGcCoordinator::new(database.clone(), uow.clone(), recovery.clone());
        let cancellation = CancellationToken::new();
        let admission = Arc::new(RwLock::new(true));
        let receipt_custody = receipt_custody::ReceiptCustody::new(
            uow.standalone_receipt_writer().clone(),
            Arc::clone(&admission),
            force_stop.clone(),
        );
        if let Some(fatal_fence) = self.receipt_custody.fatal_fence() {
            receipt_custody.bind_fatal_fence(fatal_fence);
        }
        let drained = self.cancellation.is_cancelled();
        if drained {
            cancellation.cancel();
            force_stop.cancel();
        }
        let gc_task = (!drained).then(|| {
            tokio::spawn(gc::run_retention_gc_coordinator(
                gc.clone(),
                cancellation.clone(),
                force_stop.clone(),
            ))
        });
        Self {
            observers: Arc::clone(&self.observers),
            owns_observers: false,
            database,
            uow,
            config: self.config.clone(),
            gc,
            recovery,
            cancellation,
            force_stop,
            gc_task: Mutex::new(gc_task),
            admission: Arc::new(RwLock::new(!drained)),
            executing: RwLock::new(!drained),
            receipt_custody,
            streams: StdMutex::new(HashMap::new()),
            #[cfg(test)]
            stream_wait_observer: StdMutex::new(None),
            #[cfg(test)]
            retirement_batch_gate: StdMutex::new(None),
            retirement_cursor: Mutex::new(None),
            frame_receipt_retries: StdMutex::new(
                frame_receipt_retry::FrameReceiptRetries::default(),
            ),
        }
    }

    /// An authority that admits nothing, over a private throwaway database
    /// that holds no tenant's rows: the authority of a served tenant whose
    /// storage is not open, so its stanzas fail closed instead of reaching
    /// another tenant's database (ADR-0022).
    pub(crate) async fn closed() -> Result<Self, IngressStartupError> {
        let database = Database::in_memory("closed-ingress")
            .await
            .map_err(IngressStartupError::Pool)?;
        let force_stop = CancellationToken::new();
        let uow = IngressUnitOfWork::open(database.clone(), LineageConfig::default())?
            .with_delivery_stop(force_stop.clone());
        let recovery = RecoveryBinding::default();
        let admission = Arc::new(RwLock::new(false));
        let receipt_custody = receipt_custody::ReceiptCustody::new(
            uow.standalone_receipt_writer().clone(),
            Arc::clone(&admission),
            force_stop.clone(),
        );
        receipt_custody.close();
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        force_stop.cancel();
        Ok(Self {
            observers: Arc::default(),
            owns_observers: false,
            gc: gc::RetentionGcCoordinator::new(database.clone(), uow.clone(), recovery.clone()),
            recovery,
            database,
            uow,
            config: IngressConfig::default(),
            cancellation,
            force_stop,
            gc_task: Mutex::new(None),
            admission,
            executing: RwLock::new(false),
            receipt_custody,
            streams: StdMutex::new(HashMap::new()),
            #[cfg(test)]
            stream_wait_observer: StdMutex::new(None),
            #[cfg(test)]
            retirement_batch_gate: StdMutex::new(None),
            retirement_cursor: Mutex::new(None),
            frame_receipt_retries: StdMutex::new(
                frame_receipt_retry::FrameReceiptRetries::default(),
            ),
        })
    }
}

impl Drop for IngressAuthority {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.force_stop.cancel();
    }
}

pub(in crate::ingress) fn non_advancing(class: IngressDecisionClass) -> IngressDecision {
    IngressDecision {
        class,
        message_key: None,
        ordinal: None,
        alias: AliasOutcomeClass::NoOrigin,
        verdict: None,
        archive_ids: Vec::new(),
        applied_durable: Default::default(),
        external_dependencies: Vec::new(),
        external: Vec::new(),
        external_receipts: Vec::new(),
        arm_owned_receipts: Vec::new(),
        route_progress: Vec::new(),
        receipts_pending: Vec::new(),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn test_lineage_config() -> LineageConfig {
    LineageConfig {
        deployment_uuid: Some(
            "018f47b2-4b2e-7a3a-9a4c-52a5a6a90001"
                .parse()
                .expect("fixture deployment UUID"),
        ),
        action: None,
    }
}
