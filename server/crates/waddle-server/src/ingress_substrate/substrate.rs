//! Implementation behind the parent module facade.

use super::authority;
use super::refresh_retention;
use super::Arc;
use super::BareJid;
use super::DbRetryClass;
use super::EnteredTransaction;
use super::Error;
use super::Instant;
use super::MessageEnvelope;
use super::OriginId;
use super::StdDuration;
use super::Uuid;
#[cfg(test)]
use super::FAIL_ORPHAN_SWEEP;
use super::{
    acquire_supported_epoch_lock_first, acquire_supported_epoch_lock_first_in_write,
    discard_database_error, open_unattested_gc_writer, set_local_transaction_timeouts,
    IngressEntryError, IngressSubstrateError,
};
use super::{
    resolve_alias, AliasResolution, CanonicalSourceBinding, DeliveryKey, IngressOrdinal,
    MessageKey, NormalizedTarget, NormalizedTargetStorage, SemanticDigest, SmIngressId,
    StoredAlias, WireHandledCount,
};
use super::{AtomicBool, AtomicUsize, Ordering};
use super::{Database, DatabaseError, Row, Transaction};
use super::{DateTime, Duration, Utc};
use super::{Digest, Sha256};
use super::{SmIngressAppendKey, SmIngressReceiptKind};

/// The time an origin-id alias remains available after its message becomes
/// terminal.  The garbage collector receives `now` and binds the derived
/// cutoff, keeping wall-clock decisions at its caller boundary.
pub const ALIAS_RETENTION: Duration = Duration::days(8);

/// The ingress substrate's own tables under the epoch-proof triggers from
/// migration V1009. Ingress repositories write them through the typed entry,
/// and the dark definer profile reserves them to its API role.
///
/// Keep this list in lock-step with the migration manifest: tests query the
/// live catalog to ensure a newly-added ingress table cannot accidentally be
/// left outside the activation boundary.
pub const INGRESS_GUARDED_TABLES: [&str; 19] = [
    "ingress_messages",
    "ingress_origin_aliases",
    "ingress_sm_refs",
    "ingress_deliveries",
    "ingress_sm_streams",
    "ingress_effect_intents",
    "ingress_effect_receipts",
    "ingress_carbon_receipts",
    "ingress_delivery_receipts",
    "ingress_archive_dispatch",
    "ingress_send_attempts",
    "ingress_effect_descendants",
    "ingress_owner_rejections",
    "ingress_mailbox_lanes",
    "ingress_mailbox_entries",
    "ingress_room_requests",
    "ingress_room_responses",
    "ingress_room_occupants",
    "ingress_direct_requests",
];

/// The durable session authority's and the account binding store's tables,
/// under the same triggers since migration V1034.
///
/// They are not ingress tables: the runtime role writes them directly, in
/// transactions their stores open through
/// [`begin_guarded_store_writer_at`](super::begin_guarded_store_writer_at), and no
/// definer API covers them. Profiles that describe the ingress heaps alone
/// use [`INGRESS_GUARDED_TABLES`].
pub const AUTHORITY_GUARDED_TABLES: [&str; 4] = [
    "sm_durable_sessions",
    "sm_durable_operations",
    "account_resource_bindings",
    "account_resource_operations",
];

/// Every table enrolled in `ingress_epoch_guard_manifest`: a write to any of
/// them at a nonzero protocol epoch needs the transaction-local epoch proof,
/// so the epoch fences a binary that does not implement it out of all of
/// them at once.
pub const EPOCH_GUARDED_TABLES: [&str; 23] = {
    let mut tables = [""; 23];
    let mut index = 0;
    while index < INGRESS_GUARDED_TABLES.len() {
        tables[index] = INGRESS_GUARDED_TABLES[index];
        index += 1;
    }
    while index < tables.len() {
        tables[index] = AUTHORITY_GUARDED_TABLES[index - INGRESS_GUARDED_TABLES.len()];
        index += 1;
    }
    tables
};

/// Outcome of adding a child identity that requires a live message row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageWriteOutcome {
    Recorded,
    /// The identical identity pair was already durable (ambiguous-commit
    /// retry); nothing was written.
    AlreadyRecorded,
    MessageVanished,
}

/// Outcome of recording a terminal proof for a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalizeOutcome {
    Terminalized,
    AlreadyTerminal,
    MessageVanished,
}

/// Work completed by one alias garbage-collection pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AliasGcOutcome {
    pub deleted_messages: usize,
    pub deleted_orphan_proofs: usize,
    pub completed: bool,
}

/// Per-operation bounds and cooperative deadline for one alias GC run.
#[derive(Debug, Clone)]
pub struct AliasGcBudget {
    pub deadline: Instant,
    pub lock_timeout: StdDuration,
    /// Bound on each single-row statement of a candidate transaction.
    pub statement_timeout: StdDuration,
    /// Bound on the candidate scan, which walks retained history.
    pub scan_timeout: StdDuration,
    /// Committed deletions, observable by the caller even when the run is
    /// cancelled from outside before it can return its outcome.
    pub progress: AliasGcProgress,
}

/// Messages and orphan proofs committed as deleted so far by one alias GC run.
#[derive(Debug, Clone, Default)]
pub struct AliasGcProgress {
    pub(in crate::ingress_substrate) messages: Arc<AtomicUsize>,
    pub(in crate::ingress_substrate) orphan_proofs: Arc<AtomicUsize>,
    pub(in crate::ingress_substrate) orphan_cursor:
        Arc<tokio::sync::Mutex<Option<SmIngressAppendKey>>>,
    /// When the orphan sweep last COMPLETED a traversal, shared across passes.
    /// `None` until the first one, so a fresh process sweeps once promptly.
    pub(in crate::ingress_substrate) orphan_swept_at: Arc<tokio::sync::Mutex<Option<Instant>>>,
    /// A sweep is owed and has not finished yet. Shared across passes so the
    /// trigger survives a pass that ends before the traversal does: a retry
    /// carries fresh pass-local counters, so neither `deleted_messages` nor the
    /// interval can be re-derived from it.
    pub(in crate::ingress_substrate) orphan_sweep_pending: Arc<AtomicBool>,
}

impl AliasGcBudget {
    /// A new pass over the same shared traversal and sweep schedule.
    #[cfg(test)]
    pub(in crate::ingress_substrate) fn fresh_progress_pass(&self) -> Self {
        Self {
            progress: self.progress.fresh_pass(),
            ..self.clone()
        }
    }
}

impl AliasGcProgress {
    /// Start fresh accounting while retaining the traversal position across passes.
    pub(crate) fn fresh_pass(&self) -> Self {
        Self {
            orphan_cursor: self.orphan_cursor.clone(),
            orphan_swept_at: self.orphan_swept_at.clone(),
            orphan_sweep_pending: self.orphan_sweep_pending.clone(),
            ..Self::default()
        }
    }

    pub fn committed(&self) -> usize {
        self.messages.load(Ordering::Acquire)
    }

    pub fn committed_orphan_proofs(&self) -> usize {
        self.orphan_proofs.load(Ordering::Acquire)
    }

    /// Record that a sweep is owed. Survives until a traversal finishes.
    pub(in crate::ingress_substrate) fn mark_orphan_sweep_pending(&self) {
        self.orphan_sweep_pending.store(true, Ordering::Release);
    }

    pub(in crate::ingress_substrate) fn record(&self, deleted_messages: usize) {
        if deleted_messages == 0 {
            return;
        }
        self.messages.fetch_add(deleted_messages, Ordering::AcqRel);
        // Arm the sweep HERE, at the commit, not from the pass outcome. A
        // reclaimed canonical row is exactly when a cross-node append can be
        // orphaned, and a pass can still fail, be cancelled, or run out of
        // budget on a later candidate -- after this deletion is durable. Those
        // exits never reach the end of the pass, and the retry's counters are
        // fresh, so anything derived from the outcome would lose the trigger.
        self.mark_orphan_sweep_pending();
    }
}

/// PostgreSQL timeout category surfaced by alias GC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseTimeoutKind {
    Lock,
    Statement,
}

/// Typed reason an alias GC run failed.
#[derive(Debug, Error)]
pub enum AliasGcError {
    #[error("ingress alias GC database operation timed out ({kind:?})")]
    DatabaseTimeout { kind: DatabaseTimeoutKind },
    #[error(transparent)]
    Substrate(#[from] IngressSubstrateError),
}

/// Alias GC failure with all successfully committed progress retained.
#[derive(Debug, Error)]
#[error("ingress alias GC failed after deleting {deleted_messages} messages and {deleted_orphan_proofs} orphan proofs: {error}")]
pub struct AliasGcFailure {
    pub deleted_messages: usize,
    pub deleted_orphan_proofs: usize,
    #[source]
    pub error: AliasGcError,
}

/// Handle for the ingress substrate on either supported database backend.
///
/// The per-operation functions below accept a caller-owned transaction so a
/// future repository can compose ingress writes with its own atomic work.
#[derive(Clone)]
pub struct PostgresIngressSubstrate {
    pub(in crate::ingress_substrate) db: Database,
}

impl PostgresIngressSubstrate {
    /// Open the substrate against the global database.
    pub fn open(db: Database) -> Result<Self, IngressSubstrateError> {
        Ok(Self { db })
    }

    /// Begin a substrate writer; SQLite takes its write reservation. The
    /// result is the handle the write methods require, so they cannot run on
    /// a transaction opened any other way.
    #[track_caller]
    pub fn begin(
        &self,
    ) -> impl std::future::Future<Output = Result<EnteredTransaction<'_>, IngressSubstrateError>> + '_
    {
        let site = waddle_db::TxSite::caller();
        async move {
            super::begin_unattested_raw_writer_at(site, &self.db)
                .await
                .map_err(super::IngressEntryError::into_substrate_error)
        }
    }

    pub async fn record_message(
        &self,
        tx: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
        digest: &SemanticDigest,
        envelope: Option<&MessageEnvelope>,
    ) -> Result<(), IngressSubstrateError> {
        record_message(tx, message_key, digest, envelope).await
    }

    pub async fn resolve_and_record_alias(
        &self,
        tx: &mut EnteredTransaction<'_>,
        sender: &BareJid,
        target: &NormalizedTarget,
        origin_id: &OriginId,
        digest: &SemanticDigest,
        mint: impl FnOnce() -> MessageKey,
    ) -> Result<AliasResolution, IngressSubstrateError> {
        resolve_and_record_alias(tx, sender, target, origin_id, digest, mint).await
    }

    pub async fn insert_sm_ref(
        &self,
        tx: &mut EnteredTransaction<'_>,
        sm_ingress_id: SmIngressId,
        ordinal: IngressOrdinal,
        wire_h: WireHandledCount,
        message_key: MessageKey,
    ) -> Result<MessageWriteOutcome, IngressSubstrateError> {
        insert_sm_ref(tx, sm_ingress_id, ordinal, wire_h, message_key).await
    }

    pub async fn record_delivery(
        &self,
        tx: &mut EnteredTransaction<'_>,
        delivery_key: DeliveryKey,
        message_key: MessageKey,
    ) -> Result<MessageWriteOutcome, IngressSubstrateError> {
        record_delivery(tx, delivery_key, message_key).await
    }

    pub async fn terminalize_message(
        &self,
        tx: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
        proven_terminal_at: DateTime<Utc>,
    ) -> Result<TerminalizeOutcome, IngressSubstrateError> {
        terminalize_message(tx, message_key, proven_terminal_at).await
    }

    pub async fn gc_expired_aliases(
        &self,
        now: DateTime<Utc>,
        budget: AliasGcBudget,
    ) -> Result<AliasGcOutcome, AliasGcFailure> {
        gc_expired_aliases(&self.db, now, budget).await
    }
}

/// Insert immutable message content, or fill an alias-created empty envelope.
/// Retries preserve existing content and reject contradictory digests/envelopes.
pub async fn record_message(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
) -> Result<(), IngressSubstrateError> {
    record_message_in_prepared_transaction(tx, message_key, digest, envelope, None).await
}

#[allow(dead_code)] // staged repository contract; activation is intentionally deferred.
pub(crate) async fn record_message_with_source(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
    source: &CanonicalSourceBinding,
) -> Result<(), IngressSubstrateError> {
    record_message_in_prepared_transaction(tx, message_key, digest, envelope, Some(source)).await
}

pub(crate) async fn record_message_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
    source: Option<&CanonicalSourceBinding>,
) -> Result<(), IngressSubstrateError> {
    acquire_supported_epoch_lock_first(tx).await?;
    record_message_after_epoch_lock(tx, message_key, digest, envelope, source)
        .await
        .map(|_| ())
}

async fn record_message_after_epoch_lock(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
    source: Option<&CanonicalSourceBinding>,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    if insert_message(tx, message_key, digest, envelope, source).await? {
        Ok(MessageWriteOutcome::Recorded)
    } else {
        if let Some(source) = source {
            assert_source_principal_if_recorded(tx, message_key, source).await?;
        }
        authority::complete_message_envelope(tx, message_key, digest, envelope).await?;
        Ok(MessageWriteOutcome::AlreadyRecorded)
    }
}

/// [`record_message_in_prepared_transaction`] inside a synchronous write
/// closure: the same epoch check and the same statements in the same order.
pub(crate) fn record_message_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    message_key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
    source: Option<&CanonicalSourceBinding>,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    acquire_supported_epoch_lock_first_in_write(tx)?;
    if insert_message_in_write(tx, message_key, digest, envelope, source)? {
        Ok(MessageWriteOutcome::Recorded)
    } else {
        if let Some(source) = source {
            assert_source_principal_if_recorded_in_write(tx, message_key, source)?;
        }
        authority::complete_message_envelope_in_write(tx, message_key, digest, envelope)?;
        Ok(MessageWriteOutcome::AlreadyRecorded)
    }
}

pub(in crate::ingress_substrate) async fn insert_message(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
    source: Option<&CanonicalSourceBinding>,
) -> Result<bool, IngressSubstrateError> {
    let inserted = tx
        .execute(
            INSERT_MESSAGE_SQLITE,
            insert_message_params(message_key, digest, envelope, source)?,
        )
        .await
        .map_err(discard_database_error)?;
    Ok(inserted == 1)
}

/// [`insert_message`] inside a synchronous write closure.
fn insert_message_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    message_key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
    source: Option<&CanonicalSourceBinding>,
) -> Result<bool, IngressSubstrateError> {
    let inserted = tx
        .execute(
            INSERT_MESSAGE_SQLITE,
            insert_message_params(message_key, digest, envelope, source)?,
        )
        .map_err(discard_database_error)?;
    Ok(inserted == 1)
}

fn insert_message_params(
    message_key: MessageKey,
    digest: &SemanticDigest,
    envelope: Option<&MessageEnvelope>,
    source: Option<&CanonicalSourceBinding>,
) -> Result<Vec<crate::db::Value>, IngressSubstrateError> {
    let (digest_version, digest_bytes) = digest.to_storage();
    Ok(crate::db_params![
        message_key.to_storage().to_string(),
        i32::from(digest_version),
        digest_bytes.to_vec(),
        envelope.map(|value| value.version().to_storage()),
        envelope.map(authority::serialize_envelope).transpose()?,
        source.map(|_| 1_i32),
        source.map(|source| source.principal().bare_jid().to_string()),
        source.map(|source| source.principal().auth_context_id().as_uuid().to_string()),
        source.map(|source| source.principal().auth_context_version().get().to_string()),
        source.map(|source| source.principal().auth_epoch().get().to_string()),
        source.and_then(|source| source
            .sm_occurrence()
            .map(|(id, _)| id.to_storage().to_string())),
        source.and_then(|source| source
            .sm_occurrence()
            .map(|(_, ordinal)| ordinal.to_storage().to_string())),
    ])
}

const SOURCE_PRINCIPAL_SQLITE: &str = "SELECT source_binding_version, source_bare_jid, source_auth_context_id, source_auth_context_version, source_auth_epoch FROM ingress_messages WHERE message_key = ?";

async fn assert_source_principal_if_recorded(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    source: &CanonicalSourceBinding,
) -> Result<(), IngressSubstrateError> {
    let mut rows = tx
        .query(
            SOURCE_PRINCIPAL_SQLITE,
            crate::db_params![message_key.to_storage().to_string()],
        )
        .await
        .map_err(discard_database_error)?;
    let row = rows.next().await.map_err(discard_database_error)?;
    check_source_principal(row, source)
}

/// [`assert_source_principal_if_recorded`] inside a synchronous write closure.
fn assert_source_principal_if_recorded_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    message_key: MessageKey,
    source: &CanonicalSourceBinding,
) -> Result<(), IngressSubstrateError> {
    let row = tx
        .query_one(
            SOURCE_PRINCIPAL_SQLITE,
            crate::db_params![message_key.to_storage().to_string()],
        )
        .map_err(discard_database_error)?;
    check_source_principal(row, source)
}

/// A recorded source binding must name the offering principal exactly.
fn check_source_principal(
    row: Option<Row>,
    source: &CanonicalSourceBinding,
) -> Result<(), IngressSubstrateError> {
    let Some(row) = row else {
        return Err(IngressSubstrateError::RelayedAliasUnproven);
    };
    let version: Option<i32> = row.get(0).map_err(discard_database_error)?;
    if version.is_none() {
        // Legacy rows remain untouched and cannot gain source authority by replay.
        return Ok(());
    }
    let stored_bare: String = row.get(1).map_err(discard_database_error)?;
    let stored_context: String = row.get(2).map_err(discard_database_error)?;
    let stored_version: String = row.get(3).map_err(discard_database_error)?;
    let stored_epoch: String = row.get(4).map_err(discard_database_error)?;
    let principal = source.principal();
    if version != Some(1)
        || stored_bare != principal.bare_jid().to_string()
        || stored_context != principal.auth_context_id().as_uuid().to_string()
        || stored_version != principal.auth_context_version().get().to_string()
        || stored_epoch != principal.auth_epoch().get().to_string()
    {
        return Err(IngressSubstrateError::SourceBindingConflict);
    }
    Ok(())
}

/// Resolve and atomically persist one sender/target/origin-id alias.
///
/// An existing alias is read with its message digest in one joined locked
/// query.  On a concurrent first-insert loss, the unreferenced candidate is
/// removed before repeating that same query, so neither outcome observes an
/// impossible alias/digest split.
pub async fn resolve_and_record_alias(
    tx: &mut EnteredTransaction<'_>,
    sender: &BareJid,
    target: &NormalizedTarget,
    origin_id: &OriginId,
    digest: &SemanticDigest,
    mint: impl FnOnce() -> MessageKey,
) -> Result<AliasResolution, IngressSubstrateError> {
    resolve_alias_in_prepared_transaction(tx, sender, target, origin_id, digest, None, mint).await
}

// Dark API for the staged source-binding contract; production activation is
// deliberately deferred until caller and role contracts are complete.
#[allow(dead_code)]
pub(crate) async fn resolve_and_record_alias_with_source(
    tx: &mut EnteredTransaction<'_>,
    sender: &BareJid,
    target: &NormalizedTarget,
    origin_id: &OriginId,
    digest: &SemanticDigest,
    source: &CanonicalSourceBinding,
    mint: impl FnOnce() -> MessageKey,
) -> Result<AliasResolution, IngressSubstrateError> {
    resolve_alias_in_prepared_transaction(tx, sender, target, origin_id, digest, Some(source), mint)
        .await
}

pub(crate) async fn resolve_alias_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    sender: &BareJid,
    target: &NormalizedTarget,
    origin_id: &OriginId,
    digest: &SemanticDigest,
    source: Option<&CanonicalSourceBinding>,
    mint: impl FnOnce() -> MessageKey,
) -> Result<AliasResolution, IngressSubstrateError> {
    acquire_supported_epoch_lock_first(tx).await?;
    let alias_key = AliasStorageKey::new(sender, target, origin_id);
    if let Some(stored) = locked_alias(tx, &alias_key).await? {
        if let Some(source) = source {
            assert_source_principal_if_recorded(tx, stored.key, source).await?;
        }
        return Ok(resolve_alias(true, digest, Some(&stored), mint));
    }

    let candidate = resolve_alias(true, digest, None, mint);
    let candidate_key = inserted_candidate_key(&candidate)?;
    if !insert_message(tx, candidate_key, digest, None, source).await? {
        return Err(IngressSubstrateError::MessageContentConflict);
    }
    let inserted = tx
        .execute(
            INSERT_ALIAS_SQLITE,
            insert_alias_params(&alias_key, candidate_key),
        )
        .await
        .map_err(discard_database_error)?;
    if inserted == 1 {
        return Ok(candidate);
    }

    tx.execute(
        DELETE_CANDIDATE_SQLITE,
        delete_candidate_params(candidate_key),
    )
    .await
    .map_err(discard_database_error)?;

    let stored = locked_alias(tx, &alias_key)
        .await?
        .ok_or(IngressSubstrateError::AliasMissingAfterConflict)?;
    if let Some(source) = source {
        assert_source_principal_if_recorded(tx, stored.key, source).await?;
    }
    Ok(resolve_alias(true, digest, Some(&stored), || candidate_key))
}

/// [`resolve_alias_in_prepared_transaction`] inside a synchronous write
/// closure: the same epoch check, the same statements in the same order, and
/// the same removal of a losing candidate.
pub(crate) fn resolve_alias_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    sender: &BareJid,
    target: &NormalizedTarget,
    origin_id: &OriginId,
    digest: &SemanticDigest,
    source: Option<&CanonicalSourceBinding>,
    mint: impl FnOnce() -> MessageKey,
) -> Result<AliasResolution, IngressSubstrateError> {
    acquire_supported_epoch_lock_first_in_write(tx)?;
    let alias_key = AliasStorageKey::new(sender, target, origin_id);
    if let Some(stored) = locked_alias_in_write(tx, &alias_key)? {
        if let Some(source) = source {
            assert_source_principal_if_recorded_in_write(tx, stored.key, source)?;
        }
        return Ok(resolve_alias(true, digest, Some(&stored), mint));
    }

    let candidate = resolve_alias(true, digest, None, mint);
    let candidate_key = inserted_candidate_key(&candidate)?;
    if !insert_message_in_write(tx, candidate_key, digest, None, source)? {
        return Err(IngressSubstrateError::MessageContentConflict);
    }
    let inserted = tx
        .execute(
            INSERT_ALIAS_SQLITE,
            insert_alias_params(&alias_key, candidate_key),
        )
        .map_err(discard_database_error)?;
    if inserted == 1 {
        return Ok(candidate);
    }

    tx.execute(
        DELETE_CANDIDATE_SQLITE,
        delete_candidate_params(candidate_key),
    )
    .map_err(discard_database_error)?;

    let stored = locked_alias_in_write(tx, &alias_key)?
        .ok_or(IngressSubstrateError::AliasMissingAfterConflict)?;
    if let Some(source) = source {
        assert_source_principal_if_recorded_in_write(tx, stored.key, source)?;
    }
    Ok(resolve_alias(true, digest, Some(&stored), || candidate_key))
}

/// The key a first insert minted: any other resolution of an absent alias is
/// an invariant failure.
fn inserted_candidate_key(
    candidate: &AliasResolution,
) -> Result<MessageKey, IngressSubstrateError> {
    match candidate {
        AliasResolution::Aliased(waddle_xmpp::ingress::AliasOutcome::Inserted(key)) => Ok(*key),
        _ => Err(IngressSubstrateError::AliasMissingAfterConflict),
    }
}

fn insert_alias_params(
    alias_key: &AliasStorageKey<'_>,
    candidate: MessageKey,
) -> Vec<crate::db::Value> {
    crate::db_params![
        alias_key.hash.to_vec(),
        alias_key.sender.to_string(),
        alias_key.target.kind(),
        alias_key.target.jid(),
        alias_key.origin_id.as_str(),
        candidate.to_storage().to_string(),
    ]
}

fn delete_candidate_params(candidate: MessageKey) -> Vec<crate::db::Value> {
    crate::db_params![candidate.to_storage().to_string()]
}

/// Prove an existing relayed origin against its exact canonical parent.
///
/// The caller has already acquired the epoch and room-claim fences. PostgreSQL
/// retains row locks on the supplied parent, then the alias, until transaction
/// end. NOWAIT on the alias avoids waiting in a reverse lock order. SQLite uses
/// the caller's BEGIN IMMEDIATE writer serialization. Neither path discovers or
/// creates another parent.
#[cfg(test)]
pub(crate) async fn assert_relayed_alias_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    sender: &BareJid,
    target: &NormalizedTarget,
    origin_id: &OriginId,
    digest: &SemanticDigest,
) -> Result<(), IngressSubstrateError> {
    if !lock_message_for_child_in_prepared_transaction(tx, message_key).await? {
        return Err(IngressSubstrateError::RelayedAliasUnproven);
    }

    let alias_key = AliasStorageKey::new(sender, target, origin_id);
    let mut rows = tx
        .query(
            RELAYED_ALIAS_SQLITE,
            relayed_alias_params(&alias_key, message_key),
        )
        .await
        .map_err(relayed_alias_lock_error)?;
    let row = rows.next().await.map_err(relayed_alias_lock_error)?;
    check_relayed_alias(row, &alias_key, message_key, digest)
}

/// [`assert_relayed_alias_in_prepared_transaction`] inside a synchronous
/// write closure.
pub(crate) fn assert_relayed_alias_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    message_key: MessageKey,
    sender: &BareJid,
    target: &NormalizedTarget,
    origin_id: &OriginId,
    digest: &SemanticDigest,
) -> Result<(), IngressSubstrateError> {
    if !lock_message_for_child_in_write(tx, message_key)? {
        return Err(IngressSubstrateError::RelayedAliasUnproven);
    }

    let alias_key = AliasStorageKey::new(sender, target, origin_id);
    let row = tx
        .query_one(
            RELAYED_ALIAS_SQLITE,
            relayed_alias_params(&alias_key, message_key),
        )
        .map_err(relayed_alias_lock_error)?;
    check_relayed_alias(row, &alias_key, message_key, digest)
}

const RELAYED_ALIAS_SQLITE: &str = "SELECT m.message_key, m.digest_version, m.digest, a.sender_bare_jid, a.target_kind, a.target_jid, a.origin_id FROM ingress_origin_aliases a JOIN ingress_messages m USING (message_key) WHERE a.alias_key_hash = ? AND a.message_key = ?";

fn relayed_alias_params(
    alias_key: &AliasStorageKey<'_>,
    message_key: MessageKey,
) -> Vec<crate::db::Value> {
    crate::db_params![
        alias_key.hash.to_vec(),
        message_key.to_storage().to_string()
    ]
}

/// The alias row must exist, name this exact identity, and bind the supplied
/// parent under the supplied digest.
fn check_relayed_alias(
    row: Option<Row>,
    alias_key: &AliasStorageKey<'_>,
    message_key: MessageKey,
    digest: &SemanticDigest,
) -> Result<(), IngressSubstrateError> {
    let row = row.ok_or(IngressSubstrateError::RelayedAliasUnproven)?;
    validate_stored_alias_identity(&row, alias_key)?;
    let stored = decode_stored_alias(&row)?;
    if stored.key != message_key || &stored.digest != digest {
        return Err(IngressSubstrateError::RelayedAliasUnproven);
    }
    Ok(())
}

fn relayed_alias_lock_error(error: DatabaseError) -> IngressSubstrateError {
    discard_database_error(error)
}

/// Attach a stream-management ordinal to a live message.
///
/// Idempotent for ambiguous-commit retries: replaying the identical
/// `(SmIngressId, ordinal) -> MessageKey` reference reports
/// [`MessageWriteOutcome::AlreadyRecorded`], while the same ordinal bound
/// to a DIFFERENT message is the typed [`IngressSubstrateError::SmOrdinalConflict`].
pub async fn insert_sm_ref(
    tx: &mut EnteredTransaction<'_>,
    sm_ingress_id: SmIngressId,
    ordinal: IngressOrdinal,
    wire_h: WireHandledCount,
    message_key: MessageKey,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    insert_sm_ref_in_prepared_transaction(tx, sm_ingress_id, ordinal, wire_h, message_key).await
}

fn sm_ref_params(
    sm_ingress_id: SmIngressId,
    ordinal: IngressOrdinal,
    wire_h: WireHandledCount,
    generation: i64,
    message_key: MessageKey,
) -> Vec<crate::db::Value> {
    crate::db_params![
        sm_ingress_id.to_storage().to_string(),
        ordinal.to_storage().to_string(),
        i64::from(wire_h.to_storage()),
        generation,
        message_key.to_storage().to_string(),
    ]
}

fn sm_ref_key_params(sm_ingress_id: SmIngressId, ordinal: IngressOrdinal) -> Vec<crate::db::Value> {
    crate::db_params![
        sm_ingress_id.to_storage().to_string(),
        ordinal.to_storage().to_string(),
    ]
}

/// A reference that already exists can be an idempotent retry only when the
/// ordinal is bound to this message; the wire binding is then read to settle
/// it ([`sm_ref_replayed`]).
fn sm_ref_binding_to_check(
    existing: Option<MessageKey>,
    message_key: MessageKey,
) -> Result<(), IngressSubstrateError> {
    if existing == Some(message_key) {
        Ok(())
    } else {
        Err(IngressSubstrateError::SmOrdinalConflict)
    }
}

/// The outcome of a replayed reference whose wire binding was read.
fn sm_ref_replayed(
    binding: Option<(MessageKey, IngressOrdinal)>,
    message_key: MessageKey,
    ordinal: IngressOrdinal,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    if binding == Some((message_key, ordinal)) {
        Ok(MessageWriteOutcome::AlreadyRecorded)
    } else {
        Err(IngressSubstrateError::SmOrdinalConflict)
    }
}

pub(crate) async fn insert_sm_ref_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    sm_ingress_id: SmIngressId,
    ordinal: IngressOrdinal,
    wire_h: WireHandledCount,
    message_key: MessageKey,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    acquire_supported_epoch_lock_first(tx).await?;
    if !lock_message_for_child_in_prepared_transaction(tx, message_key).await? {
        return Ok(MessageWriteOutcome::MessageVanished);
    }
    let generation = authority::wire_generation(tx, sm_ingress_id, wire_h).await?;
    let inserted = tx
        .execute(
            INSERT_SM_REF_SQLITE,
            sm_ref_params(sm_ingress_id, ordinal, wire_h, generation, message_key),
        )
        .await
        .map_err(discard_database_error)?;
    if inserted == 1 {
        super::retention::invalidate_retention_in_prepared_transaction(tx, message_key).await?;
        return Ok(MessageWriteOutcome::Recorded);
    }
    let existing = stored_child_message_key(
        tx,
        READ_SM_REF_SQLITE,
        sm_ref_key_params(sm_ingress_id, ordinal),
    )
    .await?;
    sm_ref_binding_to_check(existing, message_key)?;
    let binding =
        authority::lookup_wire_binding_in_prepared_transaction(tx, sm_ingress_id, wire_h).await?;
    sm_ref_replayed(binding, message_key, ordinal)
}

/// [`insert_sm_ref_in_prepared_transaction`] inside a synchronous write
/// closure: the same statements in the same order, with the same outcomes.
pub(crate) fn insert_sm_ref_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    sm_ingress_id: SmIngressId,
    ordinal: IngressOrdinal,
    wire_h: WireHandledCount,
    message_key: MessageKey,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    acquire_supported_epoch_lock_first_in_write(tx)?;
    if !lock_message_for_child_in_write(tx, message_key)? {
        return Ok(MessageWriteOutcome::MessageVanished);
    }
    let generation = authority::wire_generation_in_write(tx, sm_ingress_id, wire_h)?;
    let inserted = tx
        .execute(
            INSERT_SM_REF_SQLITE,
            sm_ref_params(sm_ingress_id, ordinal, wire_h, generation, message_key),
        )
        .map_err(discard_database_error)?;
    if inserted == 1 {
        super::retention::invalidate_retention_in_write(tx, message_key)?;
        return Ok(MessageWriteOutcome::Recorded);
    }
    let existing = decode_child_message_key(
        tx.query_one(
            READ_SM_REF_SQLITE,
            sm_ref_key_params(sm_ingress_id, ordinal),
        )
        .map_err(discard_database_error)?,
    )?;
    sm_ref_binding_to_check(existing, message_key)?;
    let binding = authority::lookup_wire_binding_in_write(tx, sm_ingress_id, wire_h)?;
    sm_ref_replayed(binding, message_key, ordinal)
}

/// Record a delivery/effect identity for a live message.
///
/// Idempotent for ambiguous-commit retries, mirroring [`insert_sm_ref`]:
/// the identical `DeliveryKey -> MessageKey` pair reports
/// [`MessageWriteOutcome::AlreadyRecorded`]; the same key bound to a
/// different message is [`IngressSubstrateError::DeliveryKeyConflict`].
pub async fn record_delivery(
    tx: &mut EnteredTransaction<'_>,
    delivery_key: DeliveryKey,
    message_key: MessageKey,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    record_delivery_in_prepared_transaction(tx, delivery_key, message_key).await
}

pub(crate) async fn record_delivery_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    delivery_key: DeliveryKey,
    message_key: MessageKey,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    acquire_supported_epoch_lock_first(tx).await?;
    record_delivery_after_epoch_lock(tx, delivery_key, message_key).await
}

async fn record_delivery_after_epoch_lock(
    tx: &mut EnteredTransaction<'_>,
    delivery_key: DeliveryKey,
    message_key: MessageKey,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    if !lock_message_for_child_in_prepared_transaction(tx, message_key).await? {
        return Ok(MessageWriteOutcome::MessageVanished);
    }

    let inserted = tx
        .execute(
            INSERT_DELIVERY_SQLITE,
            delivery_params(delivery_key, message_key),
        )
        .await
        .map_err(discard_database_error)?;
    if let Some(outcome) = recorded_by_insert(inserted) {
        return Ok(outcome);
    }
    let existing = stored_child_message_key(
        tx,
        READ_DELIVERY_SQLITE,
        crate::db_params![delivery_key.to_storage().to_string()],
    )
    .await?;
    existing_delivery_outcome(existing, message_key)
}

/// [`record_delivery_in_prepared_transaction`] inside a synchronous write
/// closure: the same statements in the same order, with the same outcomes.
pub(crate) fn record_delivery_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    delivery_key: DeliveryKey,
    message_key: MessageKey,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    acquire_supported_epoch_lock_first_in_write(tx)?;
    if !lock_message_for_child_in_write(tx, message_key)? {
        return Ok(MessageWriteOutcome::MessageVanished);
    }
    let inserted = tx
        .execute(
            INSERT_DELIVERY_SQLITE,
            delivery_params(delivery_key, message_key),
        )
        .map_err(discard_database_error)?;
    if let Some(outcome) = recorded_by_insert(inserted) {
        return Ok(outcome);
    }
    let existing = decode_child_message_key(
        tx.query_one(
            READ_DELIVERY_SQLITE,
            crate::db_params![delivery_key.to_storage().to_string()],
        )
        .map_err(discard_database_error)?,
    )?;
    existing_delivery_outcome(existing, message_key)
}

fn delivery_params(delivery_key: DeliveryKey, message_key: MessageKey) -> Vec<crate::db::Value> {
    crate::db_params![
        delivery_key.to_storage().to_string(),
        message_key.to_storage().to_string(),
    ]
}

/// The outcome a delivery insert settles by itself: one row written.
fn recorded_by_insert(inserted: u64) -> Option<MessageWriteOutcome> {
    (inserted == 1).then_some(MessageWriteOutcome::Recorded)
}

/// A conflicting insert is an idempotent retry only for the same message.
fn existing_delivery_outcome(
    existing: Option<MessageKey>,
    message_key: MessageKey,
) -> Result<MessageWriteOutcome, IngressSubstrateError> {
    if existing == Some(message_key) {
        Ok(MessageWriteOutcome::AlreadyRecorded)
    } else {
        Err(IngressSubstrateError::DeliveryKeyConflict)
    }
}

/// Record a terminal proof once; later calls preserve the first proof time.
pub async fn terminalize_message(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    proven_terminal_at: DateTime<Utc>,
) -> Result<TerminalizeOutcome, IngressSubstrateError> {
    terminalize_message_in_prepared_transaction(tx, message_key, proven_terminal_at).await
}

pub(crate) async fn terminalize_message_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    proven_terminal_at: DateTime<Utc>,
) -> Result<TerminalizeOutcome, IngressSubstrateError> {
    acquire_supported_epoch_lock_first(tx).await?;
    if !lock_message_for_child_in_prepared_transaction(tx, message_key).await? {
        return Ok(TerminalizeOutcome::MessageVanished);
    }
    let changed = tx
        .execute(
            TERMINALIZE_MESSAGE_SQLITE,
            terminalize_params(message_key, proven_terminal_at),
        )
        .await
        .map_err(discard_database_error)?;
    if changed == 1 {
        super::retention::refresh_retention_in_prepared_transaction(
            tx,
            message_key,
            proven_terminal_at,
        )
        .await?;
        return Ok(TerminalizeOutcome::Terminalized);
    }
    Ok(unchanged_outcome(
        message_exists_in_prepared_transaction(tx, message_key).await?,
    ))
}

/// [`terminalize_message_in_prepared_transaction`] inside a synchronous write
/// closure: the same statements in the same order.
pub(crate) fn terminalize_message_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    message_key: MessageKey,
    proven_terminal_at: DateTime<Utc>,
) -> Result<TerminalizeOutcome, IngressSubstrateError> {
    acquire_supported_epoch_lock_first_in_write(tx)?;
    if !lock_message_for_child_in_write(tx, message_key)? {
        return Ok(TerminalizeOutcome::MessageVanished);
    }
    let changed = tx
        .execute(
            TERMINALIZE_MESSAGE_SQLITE,
            terminalize_params(message_key, proven_terminal_at),
        )
        .map_err(discard_database_error)?;
    if changed == 1 {
        super::retention::refresh_retention_in_write(tx, message_key, proven_terminal_at)?;
        return Ok(TerminalizeOutcome::Terminalized);
    }
    Ok(unchanged_outcome(message_exists_in_write(tx, message_key)?))
}

fn terminalize_params(
    message_key: MessageKey,
    proven_terminal_at: DateTime<Utc>,
) -> Vec<crate::db::Value> {
    crate::db_params![
        proven_terminal_at.to_rfc3339(),
        message_key.to_storage().to_string(),
    ]
}

/// A terminal proof that changed no row either was recorded already or has no
/// row to record against.
fn unchanged_outcome(exists: bool) -> TerminalizeOutcome {
    if exists {
        TerminalizeOutcome::AlreadyTerminal
    } else {
        TerminalizeOutcome::MessageVanished
    }
}

/// Garbage collect terminal messages whose alias retention has elapsed.
///
/// Each candidate is locked before checking children.  That lock interlocks
/// with child writes and alias resolution, whose first statement on a live
/// message is `FOR UPDATE`.
pub async fn gc_expired_aliases(
    db: &Database,
    now: DateTime<Utc>,
    budget: AliasGcBudget,
) -> Result<AliasGcOutcome, AliasGcFailure> {
    // Committed deletions arm the sweep inside `AliasGcProgress::record`, at the
    // commit itself, so `?` here cannot discard the trigger even though the
    // failure carries committed progress.
    let mut outcome = gc_canonical_candidates(db, now, &budget).await?;
    if !outcome.completed {
        return Ok(outcome);
    }
    // A cross-node ledger writer can insert after its canonical parent was
    // reclaimed: authorization and append are separate transactions. Sweep
    // independently to reclaim those late proofs. Cursor-page the examined
    // rows: a filter-limited scan of healthy proofs can repeatedly hit the scan
    // timeout without ever advancing to an orphan later in retained history.
    //
    // Only sweep when it can plausibly find something. An orphan appears when a
    // canonical row is reclaimed while a cross-node append for it is still in
    // flight, so a pass that reclaimed nothing has created no new ones; the
    // interval still catches those in-flight races and anything predating this
    // code. Sweeping on every pass would add a transaction to every maintenance
    // cycle for work that is almost always absent, and the ledger is not
    // load-bearing -- nothing waits on an orphan being collected.
    if !should_sweep_orphans(&budget).await {
        return Ok(outcome);
    }
    //
    // Drain as many windows as the cooperative budget allows rather than one per
    // pass. A mid-traversal pass reports `Partial`, and the coordinator answers
    // that with its doubling failure backoff (to 30s) while consuming coalesced
    // triggers, so one window per pass would traverse at ~256 rows / 30s. Message
    // keys are time-ordered UUIDv7s, so a sustained append rate above that would
    // extend the ordered tail faster than the cursor advances: the sweep would
    // never wrap, and a late proof for an older key would stay orphaned
    // indefinitely.
    loop {
        if Instant::now() >= budget.deadline {
            outcome.completed = false;
            return Ok(outcome);
        }
        // Never fail the pass from here. Canonical collection has already
        // succeeded, and the maintenance pass that wraps this one maps a failed
        // GC phase to `MaintenanceOutcome::Failed`, which also governs the
        // recovery phase's accounting and backoff. This sweep is opportunistic
        // cleanup of rows nothing is waiting on, so a scan timeout or a
        // transient database error reports the pass incomplete -- it retries --
        // rather than dragging unrelated recovery work down with it.
        let step = match gc_orphan_proof_batch(db, &budget).await {
            Ok(step) => step,
            Err(error) => {
                tracing::warn!(%error, "ingress orphan proof sweep failed; pass stays incomplete");
                waddle_xmpp::counter_add!(
                    "waddle.ingress.gc.orphan_sweep_failed",
                    "{sweep}",
                    "Orphan append-proof sweeps that failed without failing their \
                     maintenance pass.",
                    1,
                );
                outcome.completed = false;
                return Ok(outcome);
            }
        };
        let deleted = match step {
            OrphanSweepStep::Advanced { deleted }
            | OrphanSweepStep::Finished { deleted }
            | OrphanSweepStep::BudgetExpired { deleted } => deleted,
        };
        budget
            .progress
            .orphan_proofs
            .fetch_add(deleted, Ordering::AcqRel);
        outcome.deleted_orphan_proofs += deleted;
        match step {
            OrphanSweepStep::Advanced { .. } => {}
            OrphanSweepStep::Finished { .. } => {
                budget
                    .progress
                    .orphan_sweep_pending
                    .store(false, Ordering::Release);
                *budget.progress.orphan_swept_at.lock().await = Some(Instant::now());
                return Ok(outcome);
            }
            OrphanSweepStep::BudgetExpired { .. } => {
                outcome.completed = false;
                return Ok(outcome);
            }
        }
    }
}

/// Outcome of examining one bounded orphan-sweep window.
///
/// The cursor alone cannot express this: it is `None` both when a short window
/// ended the traversal and when the budget expired before the first window
/// advanced it, and treating the second as completion would report a pass that
/// examined nothing as complete.
#[derive(Debug)]
pub(in crate::ingress_substrate) enum OrphanSweepStep {
    /// A full window was examined; the cursor advanced past it.
    Advanced { deleted: usize },
    /// A short window ended the traversal; the cursor reset to the start.
    Finished { deleted: usize },
    /// The cooperative budget expired with the traversal unfinished.
    BudgetExpired { deleted: usize },
}

/// How long the sweep may go unrun when canonical collection is reclaiming
/// nothing. Orphans are rare and nothing waits on them, so this trades
/// reclamation latency for keeping ordinary maintenance passes free of an extra
/// transaction.
pub(in crate::ingress_substrate) const ORPHAN_SWEEP_INTERVAL: StdDuration =
    StdDuration::from_secs(300);

/// Whether this pass should examine the append ledger at all.
///
/// The answer is deliberately sticky. A pass that is admitted but ends before
/// the traversal finishes leaves the sweep owed, and the retry cannot re-derive
/// that from its own fresh counters, so the flag -- not this pass's state --
/// decides.
pub(in crate::ingress_substrate) async fn should_sweep_orphans(budget: &AliasGcBudget) -> bool {
    if budget.progress.orphan_sweep_pending.load(Ordering::Acquire) {
        return true;
    }
    // Mid-traversal always continues: leaving a cursor parked would defeat the
    // paging that keeps each window bounded.
    if budget.progress.orphan_cursor.lock().await.is_some() {
        budget.progress.mark_orphan_sweep_pending();
        return true;
    }
    let swept_at = budget.progress.orphan_swept_at.lock().await;
    let due = swept_at.is_none_or(|at| at.elapsed() >= ORPHAN_SWEEP_INTERVAL);
    if due {
        // Arm, do not consume: the interval restarts when a traversal FINISHES,
        // so a pass that dies early does not silently buy another five minutes.
        budget.progress.mark_orphan_sweep_pending();
    }
    due
}

pub(in crate::ingress_substrate) async fn gc_canonical_candidates(
    db: &Database,
    now: DateTime<Utc>,
    budget: &AliasGcBudget,
) -> Result<AliasGcOutcome, AliasGcFailure> {
    let cutoff = (now - ALIAS_RETENTION).to_rfc3339();
    let mut deleted_messages = 0usize;

    loop {
        if Instant::now() >= budget.deadline {
            return Ok(AliasGcOutcome {
                deleted_orphan_proofs: 0,
                deleted_messages,
                completed: false,
            });
        }
        // Bounded batches exclude live SM/descendant custody. Ready legacy
        // rows are adopted under the same canonical lock as collection.
        let candidates = expired_candidates(db, &cutoff, budget)
            .await
            .map_err(|error| gc_failure(deleted_messages, error))?;
        if candidates.is_empty() {
            return Ok(AliasGcOutcome {
                deleted_orphan_proofs: 0,
                deleted_messages,
                completed: true,
            });
        }
        let batch_len = candidates.len();
        let batch = match gc_candidate_batch(db, now, &cutoff, candidates, budget).await {
            Ok(batch) => batch,
            Err(mut failure) => {
                failure.deleted_messages += deleted_messages;
                return Err(failure);
            }
        };
        deleted_messages += batch.deleted_messages;
        if batch.deadline_reached {
            return Ok(AliasGcOutcome {
                deleted_orphan_proofs: 0,
                deleted_messages,
                completed: false,
            });
        }
        // A candidate held by another writer stays eligible and reappears at
        // the head of every rescan, so the last batch's skips decide whether
        // the backlog is drained; a batch that processed nothing would only
        // rescan the same locked rows.
        if batch_len < GC_BATCH_LIMIT || batch.processed == 0 {
            return Ok(AliasGcOutcome {
                deleted_orphan_proofs: 0,
                deleted_messages,
                completed: batch_len < GC_BATCH_LIMIT && batch.skipped_locked == 0,
            });
        }
    }
}

/// Work done by one candidate batch.
pub(in crate::ingress_substrate) struct BatchOutcome {
    pub(in crate::ingress_substrate) deleted_messages: usize,
    /// Candidates locked and collected (their aliases are gone).
    pub(in crate::ingress_substrate) processed: usize,
    /// Candidates held by another writer, left eligible for a later run.
    pub(in crate::ingress_substrate) skipped_locked: usize,
    /// The cooperative deadline stopped the batch early.
    pub(in crate::ingress_substrate) deadline_reached: bool,
}

/// Upper bound on messages examined per GC scan.
pub(in crate::ingress_substrate) const GC_BATCH_LIMIT: usize = 256;

async fn gc_message_expired(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    cutoff: &str,
) -> Result<bool, DatabaseError> {
    let sql = "SELECT retention_eligible_at IS NOT NULL AND retention_eligible_at <= ? FROM ingress_messages WHERE message_key = ? AND terminal_at IS NOT NULL";
    let mut rows = tx
        .query(
            sql,
            crate::db_params![cutoff, message_key.to_storage().to_string()],
        )
        .await?;
    match rows.next().await? {
        Some(row) => row.get(0),
        None => Ok(false),
    }
}

async fn delete_gc_message(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<u64, DatabaseError> {
    tx.execute(
        DELETE_ALIASES_SQLITE,
        crate::db_params![message_key.to_storage().to_string()],
    )
    .await?;
    tx.execute(
        GC_DELETE_DELIVERIES_SQLITE,
        crate::db_params![message_key.to_storage().to_string()],
    )
    .await?;
    let sql = gc_retained_child_sql(tx, GC_DELETE_MESSAGE_SQLITE).await?;
    let deleted = tx
        .execute(
            &sql,
            crate::db_params![message_key.to_storage().to_string()],
        )
        .await?;
    if deleted == 1 {
        tx.execute(
            GC_DELETE_INGRESS_APPENDS_SQLITE,
            crate::db_params![message_key.to_storage().to_string()],
        )
        .await?;
    }
    Ok(deleted)
}

pub(in crate::ingress_substrate) async fn install_gc_timeouts(
    tx: &mut Transaction<'_>,
    budget: &AliasGcBudget,
    statement_timeout: StdDuration,
) -> Result<(), AliasGcError> {
    if set_local_transaction_timeouts(tx, budget.lock_timeout, statement_timeout)
        .await
        .map_err(gc_error_from_database)?
    {
        Ok(())
    } else {
        Err(AliasGcError::Substrate(IngressSubstrateError::Database {
            retry_class: DbRetryClass::NotRetryable,
            cause: None,
        }))
    }
}

/// Typed alias identity held until the driver binding edge: the sender and
/// origin-id stay borrowed as their protocol types; textual forms are read
/// only while hashing and inside `db_params!`.
pub(in crate::ingress_substrate) struct AliasStorageKey<'a> {
    pub(in crate::ingress_substrate) hash: [u8; 32],
    pub(in crate::ingress_substrate) sender: &'a BareJid,
    pub(in crate::ingress_substrate) target: NormalizedTargetStorage,
    pub(in crate::ingress_substrate) origin_id: &'a OriginId,
}

impl<'a> AliasStorageKey<'a> {
    pub(in crate::ingress_substrate) fn new(
        sender: &'a BareJid,
        target: &NormalizedTarget,
        origin_id: &'a OriginId,
    ) -> Self {
        let target = target.to_storage();
        // Uniqueness rides a fixed-width SHA-256 of the length-prefixed
        // canonical encoding: a composite B-tree key over the raw columns
        // can exceed PostgreSQL's index-row limit at maximum JID and
        // origin-id lengths.  Length prefixes keep the encoding injective.
        let sender_text = sender.to_string();
        let mut hasher = Sha256::new();
        hasher.update(b"waddle:ingress-alias-key:v1\0");
        for part in [sender_text.as_str(), target.jid(), origin_id.as_str()] {
            hasher.update(u32::try_from(part.len()).unwrap_or(u32::MAX).to_be_bytes());
            hasher.update(part.as_bytes());
        }
        hasher.update(target.kind().to_be_bytes());
        Self {
            hash: hasher.finalize().into(),
            sender,
            target,
            origin_id,
        }
    }
}

pub(in crate::ingress_substrate) async fn locked_alias(
    tx: &mut EnteredTransaction<'_>,
    key: &AliasStorageKey<'_>,
) -> Result<Option<StoredAlias>, IngressSubstrateError> {
    let mut rows = tx
        .query(LOCK_ALIAS_SQLITE, crate::db_params![key.hash.to_vec()])
        .await
        .map_err(discard_database_error)?;
    decode_locked_alias(rows.next().await.map_err(discard_database_error)?, key)
}

/// [`locked_alias`] inside a synchronous write closure.
fn locked_alias_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    key: &AliasStorageKey<'_>,
) -> Result<Option<StoredAlias>, IngressSubstrateError> {
    let row = tx
        .query_one(LOCK_ALIAS_SQLITE, crate::db_params![key.hash.to_vec()])
        .map_err(discard_database_error)?;
    decode_locked_alias(row, key)
}

fn decode_locked_alias(
    row: Option<Row>,
    key: &AliasStorageKey<'_>,
) -> Result<Option<StoredAlias>, IngressSubstrateError> {
    match row {
        Some(row) => {
            validate_stored_alias_identity(&row, key)?;
            decode_stored_alias(&row).map(Some)
        }
        None => Ok(None),
    }
}

pub(in crate::ingress_substrate) fn validate_stored_alias_identity(
    row: &Row,
    key: &AliasStorageKey<'_>,
) -> Result<(), IngressSubstrateError> {
    validate_stored_alias_identity_at(row, key, 3)
}

pub(in crate::ingress_substrate) fn validate_stored_alias_identity_at(
    row: &Row,
    key: &AliasStorageKey<'_>,
    offset: usize,
) -> Result<(), IngressSubstrateError> {
    let sender_text: String = row.get(offset).map_err(discard_database_error)?;
    let target_kind: i64 = row.get(offset + 1).map_err(discard_database_error)?;
    let target_jid: String = row.get(offset + 2).map_err(discard_database_error)?;
    let origin_text: String = row.get(offset + 3).map_err(discard_database_error)?;

    let sender = sender_text
        .parse::<BareJid>()
        .map_err(|_| IngressSubstrateError::AliasIdentityConflict)?;
    let target_kind =
        i32::try_from(target_kind).map_err(|_| IngressSubstrateError::AliasIdentityConflict)?;
    let target = NormalizedTarget::from_storage(target_kind, &target_jid)
        .map_err(|_| IngressSubstrateError::AliasIdentityConflict)?;
    let origin = OriginId::new(origin_text.clone());

    if sender != *key.sender
        || sender_text != key.sender.to_string()
        || target.to_storage() != key.target
        || target_kind != key.target.kind()
        || target_jid != key.target.jid()
        || origin != *key.origin_id
        || origin_text != key.origin_id.as_str()
    {
        return Err(IngressSubstrateError::AliasIdentityConflict);
    }
    Ok(())
}

pub(in crate::ingress_substrate) fn decode_stored_alias(
    row: &Row,
) -> Result<StoredAlias, IngressSubstrateError> {
    let key_text: String = row.get(0).map_err(discard_database_error)?;
    let digest_version: i64 = row.get(1).map_err(discard_database_error)?;
    let digest: Vec<u8> = row.get(2).map_err(discard_database_error)?;
    let key = key_text
        .parse::<Uuid>()
        .map(MessageKey::from_storage)
        .map_err(|_| IngressSubstrateError::InvalidStoredMessageKey)?;
    let digest_version =
        u8::try_from(digest_version).map_err(|_| IngressSubstrateError::InvalidStoredDigest)?;
    let digest: [u8; 32] = digest
        .try_into()
        .map_err(|_| IngressSubstrateError::InvalidStoredDigest)?;
    let digest = SemanticDigest::from_storage(digest_version, digest)
        .map_err(|_| IngressSubstrateError::InvalidStoredDigest)?;
    Ok(StoredAlias { key, digest })
}

/// Read the message key a child row (sm ref / delivery) is bound to.
pub(in crate::ingress_substrate) async fn stored_child_message_key(
    tx: &mut EnteredTransaction<'_>,
    sql: &str,
    params: impl crate::db::IntoParams,
) -> Result<Option<MessageKey>, IngressSubstrateError> {
    let mut rows = tx
        .query(sql, params)
        .await
        .map_err(discard_database_error)?;
    decode_child_message_key(rows.next().await.map_err(discard_database_error)?)
}

/// The message key a child row's first column names.
fn decode_child_message_key(row: Option<Row>) -> Result<Option<MessageKey>, IngressSubstrateError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let key_text: String = row.get(0).map_err(discard_database_error)?;
    key_text
        .parse::<Uuid>()
        .map(MessageKey::from_storage)
        .map(Some)
        .map_err(|_| IngressSubstrateError::InvalidStoredMessageKey)
}

pub(crate) async fn lock_message_for_child_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<bool, IngressSubstrateError> {
    let mut rows = tx
        .query(
            LOCK_MESSAGE_SQLITE,
            crate::db_params![message_key.to_storage().to_string()],
        )
        .await
        .map_err(discard_database_error)?;
    Ok(rows.next().await.map_err(discard_database_error)?.is_some())
}

/// [`lock_message_for_child_in_prepared_transaction`] on a synchronous write
/// closure: the same statement, so it takes the same write lock.
pub(crate) fn lock_message_for_child_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    message_key: MessageKey,
) -> Result<bool, IngressSubstrateError> {
    Ok(tx
        .query_one(
            LOCK_MESSAGE_SQLITE,
            crate::db_params![message_key.to_storage().to_string()],
        )
        .map_err(discard_database_error)?
        .is_some())
}

#[cfg(test)]
pub(in crate::ingress_substrate) async fn message_exists(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<bool, IngressSubstrateError> {
    message_exists_in_prepared_transaction(tx, message_key).await
}

async fn message_exists_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<bool, IngressSubstrateError> {
    let sql = MESSAGE_EXISTS_SQLITE;
    let mut rows = tx
        .query(sql, crate::db_params![message_key.to_storage().to_string()])
        .await
        .map_err(discard_database_error)?;
    Ok(rows.next().await.map_err(discard_database_error)?.is_some())
}

/// [`message_exists_in_prepared_transaction`] on a synchronous write closure.
fn message_exists_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    message_key: MessageKey,
) -> Result<bool, IngressSubstrateError> {
    Ok(tx
        .query_one(
            MESSAGE_EXISTS_SQLITE,
            crate::db_params![message_key.to_storage().to_string()],
        )
        .map_err(discard_database_error)?
        .is_some())
}

/// Scan the next batch of candidates under the same statement bound as the
/// per-candidate transactions, so a slow scan is classified as a statement
/// timeout instead of being cancelled from outside.
pub(in crate::ingress_substrate) async fn expired_candidates(
    db: &Database,
    cutoff: &str,
    budget: &AliasGcBudget,
) -> Result<Vec<MessageKey>, AliasGcError> {
    let mut tx = db.begin().await.map_err(gc_error_from_database)?;
    install_gc_timeouts(&mut tx, budget, budget.scan_timeout).await?;
    let candidate_sql = gc_retained_child_sql(&mut tx, GC_CANDIDATES_SQLITE)
        .await
        .map_err(gc_error_from_database)?;
    let mut rows = tx
        .query(
            &candidate_sql,
            crate::db_params![cutoff, cutoff, GC_BATCH_LIMIT as i64],
        )
        .await
        .map_err(gc_error_from_database)?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next().await.map_err(gc_error_from_database)? {
        let message_key: String = row.get(0).map_err(gc_error_from_database)?;
        let message_key = message_key
            .parse::<Uuid>()
            .map(MessageKey::from_storage)
            .map_err(|_| AliasGcError::Substrate(IngressSubstrateError::InvalidStoredMessageKey))?;
        candidates.push(message_key);
    }
    drop(rows);
    tx.commit().await.map_err(gc_error_from_database)?;
    Ok(candidates)
}

/// Pending enqueue may terminalize ingress before its offline copy is sent.
/// Retain its ordering authority just like a live SM reference. The pending
/// store owns its schema and is absent in minimal installations; inspect the
/// catalog before mentioning it in SQL. All dedup evidence remains protected,
/// and the candidate scan omits protected rows, so a
/// full batch of pending copies cannot starve collectable later messages.
/// Subqueries appended to a retention statement's SM-reference check (as
/// further `NOT EXISTS` terms: Turso has no compound SELECT in a WHERE
/// subquery): each
/// names custody that keeps a canonical message, and its child in a rejection
/// pair, out of collection.
///
/// A pending-delivery row that an archive dispatch points at retains its
/// message until the row is gone.
pub(in crate::ingress_substrate) fn retained_child_unions(
    alias: &str,
    has_pending: bool,
) -> String {
    let mut unions = String::new();
    if has_pending {
        unions.push_str(&format!(
            " ) AND NOT EXISTS ( SELECT 1 FROM ingress_archive_dispatch dispatch JOIN pending_delivery pending ON pending.row_id = dispatch.pending_row_id WHERE dispatch.message_key = {alias}.message_key AND dispatch.pending_row_id <> ''"
        ));
    }
    unions
}

const PENDING_DELIVERY_TABLE_SQL: &str =
    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pending_delivery'";

pub(in crate::ingress_substrate) async fn gc_retained_child_sql(
    tx: &mut Transaction<'_>,
    sqlite: &'static str,
) -> Result<String, DatabaseError> {
    let mut rows = tx.query(PENDING_DELIVERY_TABLE_SQL, ()).await?;
    let has_pending = rows.next().await?.is_some();
    drop(rows);
    Ok(retained_child_sql(sqlite, has_pending))
}

/// [`gc_retained_child_sql`] inside a synchronous write closure.
pub(in crate::ingress_substrate) fn gc_retained_child_sql_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    sqlite: &'static str,
) -> Result<String, DatabaseError> {
    let has_pending = tx.query_one(PENDING_DELIVERY_TABLE_SQL, ())?.is_some();
    Ok(retained_child_sql(sqlite, has_pending))
}

/// `base`, extended to retain a message a pending-delivery row still points at
/// when the pending-delivery relation exists.
fn retained_child_sql(base: &str, has_pending: bool) -> String {
    let mut sql = base.to_owned();
    if !has_pending {
        return sql;
    }
    for alias in ["m", "child"] {
        let reference =
            format!("SELECT 1 FROM ingress_sm_refs r WHERE r.message_key = {alias}.message_key");
        sql = sql.replace(
            &reference,
            &format!("{reference}{}", retained_child_unions(alias, has_pending)),
        );
    }
    sql
}

/// A mapped child is never an independent GC candidate. A source and its
/// child can only be reclaimed together after the rejected decision is latched.
#[derive(Debug)]
enum RejectionPair {
    Standalone,
    Source(MessageKey),
    Retained,
}

async fn rejection_pair(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<RejectionPair, AliasGcError> {
    let sql = "SELECT child.child_message_key, m.owner_decision, EXISTS (SELECT 1 FROM ingress_owner_rejections parent WHERE parent.child_message_key = m.message_key) FROM ingress_messages m LEFT JOIN ingress_owner_rejections child ON child.source_message_key = m.message_key WHERE m.message_key = ?";
    let mut rows = tx
        .query(sql, crate::db_params![message_key.to_storage().to_string()])
        .await
        .map_err(gc_error_from_database)?;
    let Some(row) = rows.next().await.map_err(gc_error_from_database)? else {
        return Ok(RejectionPair::Retained);
    };
    let child: Option<String> = row.get(0).map_err(gc_error_from_database)?;
    let decision: Option<i32> = row.get(1).map_err(gc_error_from_database)?;
    let is_child: bool = row.get(2).map_err(gc_error_from_database)?;
    if is_child {
        return Ok(RejectionPair::Retained);
    }
    match (child, decision) {
        (Some(child), Some(2)) => {
            let child = child.parse::<Uuid>().map_err(|_| {
                AliasGcError::Substrate(IngressSubstrateError::InvalidStoredMessageKey)
            })?;
            Ok(RejectionPair::Source(MessageKey::from_storage(child)))
        }
        (None, Some(2)) | (Some(_), _) => Ok(RejectionPair::Retained),
        (None, _) => Ok(RejectionPair::Standalone),
    }
}

async fn owner_result_retains_source(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<bool, DatabaseError> {
    let sql = "SELECT 1 FROM ingress_messages m WHERE m.message_key = ? AND (EXISTS (SELECT 1 FROM ingress_owner_rejections owner_child WHERE owner_child.source_message_key = m.message_key) OR m.owner_decision = 2 OR (m.source_binding_version IS NOT NULL AND (m.owner_decision IS NULL OR m.owner_decision = 0) AND EXISTS (SELECT 1 FROM ingress_effect_intents owner_intent WHERE owner_intent.message_key = m.message_key AND owner_intent.kind = 12)))";
    let mut rows = tx
        .query(sql, crate::db_params![message_key.to_storage().to_string()])
        .await?;
    Ok(rows.next().await?.is_some())
}

/// Why a candidate was not collected in this pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ingress_substrate) enum SkipReason {
    /// Another writer holds the row; it stays eligible for the next run.
    LockedElsewhere,
    /// The row is gone, no longer terminal, or not yet past retention.
    NotEligible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ingress_substrate) enum CandidateLock {
    Eligible,
    Skipped(SkipReason),
}

/// Lock one candidate row and report whether its retention has elapsed.
///
/// A row held by another writer — a concurrent GC run or an in-flight child
/// write — is skipped rather than waited on: the child write keeps the
/// message alive anyway, and a skipped candidate stays eligible for the next
/// run.  Only the epoch row is ever waited on, bounded by `lock_timeout`.
pub(in crate::ingress_substrate) async fn lock_eligible_terminal_message(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    cutoff: &str,
) -> Result<CandidateLock, AliasGcError> {
    let mut rows = tx
        .query(
            GC_LOCK_CANDIDATE_SQLITE,
            crate::db_params![cutoff, message_key.to_storage().to_string()],
        )
        .await
        .map_err(gc_error_from_database)?;
    let locked = rows.next().await.map_err(gc_error_from_database)?;
    drop(rows);
    match locked {
        Some(row) => {
            let expired: bool = row.get(0).map_err(gc_error_from_database)?;
            Ok(if expired {
                CandidateLock::Eligible
            } else {
                CandidateLock::Skipped(SkipReason::NotEligible)
            })
        }
        None => {
            // No row under SKIP LOCKED means either "held elsewhere" or
            // "gone / not eligible"; tell them apart without locking.
            let mut rows = tx
                .query(
                    GC_CHECK_CANDIDATE_SQLITE,
                    crate::db_params![message_key.to_storage().to_string(), cutoff],
                )
                .await
                .map_err(gc_error_from_database)?;
            let still_eligible = rows.next().await.map_err(gc_error_from_database)?.is_some();
            Ok(CandidateLock::Skipped(if still_eligible {
                SkipReason::LockedElsewhere
            } else {
                SkipReason::NotEligible
            }))
        }
    }
}

pub(in crate::ingress_substrate) fn gc_failure(
    deleted_messages: usize,
    error: AliasGcError,
) -> AliasGcFailure {
    AliasGcFailure {
        deleted_orphan_proofs: 0,
        deleted_messages,
        error,
    }
}

pub(in crate::ingress_substrate) fn gc_database_failure(
    deleted_messages: usize,
    error: DatabaseError,
) -> AliasGcFailure {
    gc_failure(deleted_messages, gc_error_from_database(error))
}

pub(in crate::ingress_substrate) fn gc_error_from_database(error: DatabaseError) -> AliasGcError {
    match database_timeout_kind(&error) {
        Some(kind) => AliasGcError::DatabaseTimeout { kind },
        None => AliasGcError::Substrate(discard_database_error(error)),
    }
}

pub(in crate::ingress_substrate) fn database_timeout_kind(
    error: &DatabaseError,
) -> Option<DatabaseTimeoutKind> {
    match error {
        DatabaseError::Tenant(waddle_tenancy::TenantDbError::TransactionTimedOut) => {
            Some(DatabaseTimeoutKind::Statement)
        }
        _ => None,
    }
}

pub(in crate::ingress_substrate) fn gc_entry_error(error: IngressEntryError) -> AliasGcError {
    match error {
        IngressEntryError::Database(error) => gc_error_from_database(error),
        IngressEntryError::BoundsUnproven => {
            AliasGcError::Substrate(IngressSubstrateError::Database {
                retry_class: DbRetryClass::NotRetryable,
                cause: None,
            })
        }
        other => AliasGcError::Substrate(other.into_substrate_error()),
    }
}

pub(in crate::ingress_substrate) const INSERT_MESSAGE_SQLITE: &str = r#"
        INSERT INTO ingress_messages (message_key, digest_version, digest, envelope_version, envelope, source_binding_version, source_bare_jid, source_auth_context_id, source_auth_context_version, source_auth_epoch, source_sm_ingress_id, source_ingress_ordinal)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT (message_key) DO NOTHING
        "#;
pub(in crate::ingress_substrate) const INSERT_ALIAS_SQLITE: &str = r#"
            INSERT INTO ingress_origin_aliases
                (alias_key_hash, sender_bare_jid, target_kind, target_jid, origin_id, message_key)
            VALUES (?, ?, ?, ?, ?, ?)
            ON CONFLICT (alias_key_hash) DO NOTHING
            "#;
pub(in crate::ingress_substrate) const DELETE_CANDIDATE_SQLITE: &str =
    r#"DELETE FROM ingress_messages WHERE message_key = ?"#;
pub(in crate::ingress_substrate) const INSERT_SM_REF_SQLITE: &str = r#"
            INSERT INTO ingress_sm_refs (sm_ingress_id, ingress_ordinal, wire_h, wire_generation, message_key)
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT (sm_ingress_id, ingress_ordinal) DO NOTHING
            "#;
pub(in crate::ingress_substrate) const READ_SM_REF_SQLITE: &str = r#"
        SELECT message_key FROM ingress_sm_refs
        WHERE sm_ingress_id = ? AND ingress_ordinal = ?
        "#;
pub(in crate::ingress_substrate) const INSERT_DELIVERY_SQLITE: &str = r#"
            INSERT INTO ingress_deliveries (delivery_key, message_key)
            VALUES (?, ?)
            ON CONFLICT (delivery_key) DO NOTHING
            "#;
pub(in crate::ingress_substrate) const READ_DELIVERY_SQLITE: &str =
    r#"SELECT message_key FROM ingress_deliveries WHERE delivery_key = ?"#;
pub(in crate::ingress_substrate) const TERMINALIZE_MESSAGE_SQLITE: &str = r#"
            UPDATE ingress_messages
            SET terminal_at = ?
            WHERE message_key = ? AND terminal_at IS NULL
            "#;
pub(in crate::ingress_substrate) const DELETE_ALIASES_SQLITE: &str =
    r#"DELETE FROM ingress_origin_aliases WHERE message_key = ?"#;
// Pending custody owns its replay payload independently of both the session
// and canonical ingress retention. Only positively discharged custody can be
// reclaimed with its canonical row or by the orphan sweep (#1760).
pub(in crate::ingress_substrate) const GC_DELETE_INGRESS_APPENDS_SQLITE: &str =
    r#"DELETE FROM sm_ingress_appends WHERE message_key = ? AND disposition <> 0"#;
pub(in crate::ingress_substrate) const GC_ORPHAN_WINDOW_SQLITE: &str = r#"
    SELECT a.message_key, a.receipt_kind, a.semantic_identity_hash, a.resource,
        NOT EXISTS (
            SELECT 1 FROM ingress_messages m WHERE m.message_key = a.message_key
        ) AS orphan
    FROM sm_ingress_appends a
    WHERE a.disposition <> 0
    ORDER BY a.message_key, a.receipt_kind, a.semantic_identity_hash, a.resource
    LIMIT ?
"#;
pub(in crate::ingress_substrate) const GC_ORPHAN_WINDOW_AFTER_SQLITE: &str = r#"
    SELECT a.message_key, a.receipt_kind, a.semantic_identity_hash, a.resource,
        NOT EXISTS (
            SELECT 1 FROM ingress_messages m WHERE m.message_key = a.message_key
        ) AS orphan
    FROM sm_ingress_appends a
    WHERE a.disposition <> 0 AND (a.message_key, a.receipt_kind, a.semantic_identity_hash, a.resource) > (?, ?, ?, ?)
    ORDER BY a.message_key, a.receipt_kind, a.semantic_identity_hash, a.resource
    LIMIT ?
"#;
pub(in crate::ingress_substrate) const GC_DELETE_ORPHAN_PROOFS_SQLITE: &str = r#"
    DELETE FROM sm_ingress_appends
    WHERE message_key = ? AND receipt_kind = ? AND semantic_identity_hash = ? AND resource = ?
      AND disposition <> 0
      AND NOT EXISTS (
          SELECT 1 FROM ingress_messages m WHERE m.message_key = sm_ingress_appends.message_key
      )
"#;
pub(in crate::ingress_substrate) const GC_DELETE_DELIVERIES_SQLITE: &str =
    r#"DELETE FROM ingress_deliveries WHERE message_key = ?"#;
pub(in crate::ingress_substrate) const GC_DELETE_MESSAGE_SQLITE: &str = r#"
                DELETE FROM ingress_messages AS m
                WHERE m.message_key = ?
                  AND NOT EXISTS (
                      SELECT 1 FROM ingress_origin_aliases a WHERE a.message_key = m.message_key
                  )
                  AND NOT EXISTS (
                      SELECT 1 FROM ingress_sm_refs r WHERE r.message_key = m.message_key
                  )
                  AND NOT EXISTS (
                      SELECT 1 FROM ingress_owner_rejections owner_child WHERE owner_child.source_message_key = m.message_key
                  )
                  AND NOT (m.source_binding_version IS NOT NULL AND (m.owner_decision IS NULL OR m.owner_decision = 0)
                      AND EXISTS (SELECT 1 FROM ingress_effect_intents owner_intent WHERE owner_intent.message_key = m.message_key AND owner_intent.kind = 12))
                  AND NOT EXISTS (
                      SELECT 1 FROM ingress_deliveries d WHERE d.message_key = m.message_key
                  )
                "#;
pub(in crate::ingress_substrate) const LOCK_ALIAS_SQLITE: &str = r#"
            SELECT m.message_key, m.digest_version, m.digest,
                   a.sender_bare_jid, a.target_kind, a.target_jid, a.origin_id
            FROM ingress_origin_aliases a
            JOIN ingress_messages m USING (message_key)
            WHERE a.alias_key_hash = ?

            "#;
pub(in crate::ingress_substrate) const LOCK_MESSAGE_SQLITE: &str =
    r#"SELECT 1 FROM ingress_messages WHERE message_key = ? "#;
pub(in crate::ingress_substrate) const MESSAGE_EXISTS_SQLITE: &str =
    r#"SELECT 1 FROM ingress_messages WHERE message_key = ?"#;
// Eligibility is shared with the CNPG query; see the retention predicate in
// docs/operations/ingress-authority.md and gc_monitoring_predicate_matches_collector.
pub(in crate::ingress_substrate) const GC_CANDIDATES_SQLITE: &str = r#"
            SELECT m.message_key
            FROM ingress_messages m
            WHERE m.terminal_at IS NOT NULL
              AND (m.retention_eligible_at IS NULL OR m.retention_eligible_at <= ?)
              AND NOT EXISTS (
                  SELECT 1 FROM ingress_effect_intents i WHERE i.message_key = m.message_key
                    AND NOT EXISTS (
                        SELECT 1 FROM ingress_effect_receipts r
                        WHERE r.message_key = i.message_key AND r.kind = i.kind
                          AND r.semantic_identity_hash = i.semantic_identity_hash
                    )
              )
              AND NOT EXISTS (
                  SELECT 1 FROM ingress_sm_refs r WHERE r.message_key = m.message_key
              )
              AND NOT EXISTS (
                  SELECT 1 FROM ingress_owner_rejections parent WHERE parent.child_message_key = m.message_key
              )
              AND (m.owner_decision IS NULL OR m.owner_decision <> 2 OR EXISTS (
                  SELECT 1 FROM ingress_owner_rejections owner_child WHERE owner_child.source_message_key = m.message_key
              ))
              AND NOT EXISTS (
                  SELECT 1 FROM ingress_owner_rejections pair WHERE pair.source_message_key = m.message_key
                    AND (m.owner_decision IS NULL OR m.owner_decision <> 2 OR NOT EXISTS (
                      SELECT 1 FROM ingress_messages child WHERE child.message_key = pair.child_message_key
                        AND child.terminal_at IS NOT NULL
                        AND (child.retention_eligible_at IS NULL OR child.retention_eligible_at <= ?)
                        AND NOT EXISTS (SELECT 1 FROM ingress_sm_refs r WHERE r.message_key = child.message_key)
                        AND NOT EXISTS (SELECT 1 FROM ingress_effect_descendants d WHERE d.message_key = child.message_key AND d.settled_at IS NULL)
                        AND NOT EXISTS (SELECT 1 FROM ingress_owner_rejections nested WHERE nested.source_message_key = child.message_key)
                        AND (child.owner_decision IS NULL OR child.owner_decision <> 2)
                        AND NOT (child.source_binding_version IS NOT NULL AND (child.owner_decision IS NULL OR child.owner_decision = 0)
                          AND EXISTS (SELECT 1 FROM ingress_effect_intents owner_intent WHERE owner_intent.message_key = child.message_key AND owner_intent.kind = 12))
                        AND NOT EXISTS (SELECT 1 FROM ingress_effect_intents i WHERE i.message_key = child.message_key AND NOT EXISTS (
                          SELECT 1 FROM ingress_effect_receipts r WHERE r.message_key = i.message_key AND r.kind = i.kind AND r.semantic_identity_hash = i.semantic_identity_hash))
                    ))
              )
              AND NOT (m.source_binding_version IS NOT NULL AND (m.owner_decision IS NULL OR m.owner_decision = 0)
                  AND EXISTS (SELECT 1 FROM ingress_effect_intents owner_intent WHERE owner_intent.message_key = m.message_key AND owner_intent.kind = 12))
              AND NOT EXISTS (
                  SELECT 1 FROM ingress_effect_descendants d WHERE d.message_key = m.message_key AND d.settled_at IS NULL
              )
            ORDER BY m.retention_eligible_at, m.message_key
            LIMIT ?
            "#;
pub(in crate::ingress_substrate) const GC_LOCK_CANDIDATE_SQLITE: &str = r#"
            SELECT retention_eligible_at IS NULL OR retention_eligible_at <= ?
            FROM ingress_messages
            WHERE message_key = ? AND terminal_at IS NOT NULL

            "#;
pub(in crate::ingress_substrate) const GC_CHECK_CANDIDATE_SQLITE: &str = r#"
                    SELECT 1
                    FROM ingress_messages
                    WHERE message_key = ?
                      AND terminal_at IS NOT NULL
                      AND (retention_eligible_at IS NULL OR retention_eligible_at <= ?)
                    "#;

pub(in crate::ingress_substrate) async fn gc_orphan_proof_batch(
    db: &Database,
    budget: &AliasGcBudget,
) -> Result<OrphanSweepStep, AliasGcError> {
    #[cfg(test)]
    if FAIL_ORPHAN_SWEEP.try_with(|fail| *fail).unwrap_or(false) {
        return Err(AliasGcError::Substrate(IngressSubstrateError::Database {
            retry_class: DbRetryClass::SerializationFailure,
            cause: None,
        }));
    }
    // Serialize windows sharing a traversal so a slower pass cannot rewind it.
    let mut cursor = budget.progress.orphan_cursor.lock().await;
    // READ COMMITTED and the epoch share lock with its proof are held
    // through commit, so the orphan scan starts from a snapshot taken after
    // the epoch lock and activation cannot change the live epoch between the
    // canonical-parent scan and deletion of its orphan proof. This
    // transaction only deletes `sm_ingress_appends`, which V1009 does not
    // guard, but it reads guarded canonical state. A physically attested
    // pool begins through the typed ingress entry, which also attests the
    // connection.
    let mut tx = {
        let unproven = open_unattested_gc_writer(db, budget.lock_timeout, budget.statement_timeout)
            .await
            .map_err(gc_entry_error)?;
        if Instant::now() >= budget.deadline {
            return Ok(OrphanSweepStep::BudgetExpired { deleted: 0 });
        }
        unproven.prove_epoch().await.map_err(gc_entry_error)?
    };
    if Instant::now() >= budget.deadline {
        return Ok(OrphanSweepStep::BudgetExpired { deleted: 0 });
    }
    install_gc_timeouts(&mut tx, budget, budget.scan_timeout).await?;
    let mut rows = if let Some(after) = cursor.as_ref() {
        tx.query(
            GC_ORPHAN_WINDOW_AFTER_SQLITE,
            crate::db_params![
                after.message_key.to_storage().to_string(),
                i64::from(after.kind.to_storage()),
                after.semantic_identity_hash.to_vec(),
                after.resource.to_string(),
                GC_BATCH_LIMIT as i64,
            ],
        )
        .await
    } else {
        tx.query(
            GC_ORPHAN_WINDOW_SQLITE,
            crate::db_params![GC_BATCH_LIMIT as i64],
        )
        .await
    }
    .map_err(gc_error_from_database)?;
    let mut window = Vec::new();
    while let Some(row) = rows.next().await.map_err(gc_error_from_database)? {
        let message_key: String = row.get(0).map_err(gc_error_from_database)?;
        let kind: i64 = row.get(1).map_err(gc_error_from_database)?;
        let hash: Vec<u8> = row.get(2).map_err(gc_error_from_database)?;
        let resource: String = row.get(3).map_err(gc_error_from_database)?;
        let key = SmIngressAppendKey {
            message_key: message_key
                .parse::<Uuid>()
                .map(MessageKey::from_storage)
                .map_err(|_| IngressSubstrateError::InvalidStoredMessageKey)?,
            kind: SmIngressReceiptKind::from_storage(
                i32::try_from(kind).map_err(|_| IngressSubstrateError::InvalidStoredEnvelope)?,
            ),
            semantic_identity_hash: hash
                .try_into()
                .map_err(|_| IngressSubstrateError::InvalidStoredDigest)?,
            resource: resource
                .parse()
                .map_err(|_| IngressSubstrateError::InvalidStoredEnvelope)?,
        };
        let orphan: bool = row.get(4).map_err(gc_error_from_database)?;
        window.push((key, orphan));
    }
    drop(rows);
    install_gc_timeouts(&mut tx, budget, budget.statement_timeout).await?;
    let mut deleted = 0;
    let mut finished_window = true;
    for (key, orphan) in &window {
        if Instant::now() >= budget.deadline {
            // Keep committed deletions useful even when the cooperative budget
            // cannot drain a whole window. Retry the remaining window next pass.
            finished_window = false;
            break;
        }
        if !orphan {
            continue;
        }
        let affected = tx
            .execute(
                GC_DELETE_ORPHAN_PROOFS_SQLITE,
                crate::db_params![
                    key.message_key.to_storage().to_string(),
                    i64::from(key.kind.to_storage()),
                    key.semantic_identity_hash.to_vec(),
                    key.resource.to_string(),
                ],
            )
            .await
            .map_err(gc_error_from_database)?;
        deleted += usize::try_from(affected).map_err(|_| {
            AliasGcError::Substrate(IngressSubstrateError::Database {
                retry_class: DbRetryClass::NotRetryable,
                cause: None,
            })
        })?;
    }
    tx.commit().await.map_err(gc_error_from_database)?;
    // Cursor advancement and the caller's accounting immediately follow commit
    // without an intervening suspension point.
    if !finished_window {
        return Ok(OrphanSweepStep::BudgetExpired { deleted });
    }
    if window.len() == GC_BATCH_LIMIT {
        *cursor = window.last().map(|(key, _)| key.clone());
        return Ok(OrphanSweepStep::Advanced { deleted });
    }
    *cursor = None;
    Ok(OrphanSweepStep::Finished { deleted })
}

pub(in crate::ingress_substrate) async fn gc_candidate_batch(
    db: &Database,
    now: DateTime<Utc>,
    cutoff: &str,
    candidates: Vec<MessageKey>,
    budget: &AliasGcBudget,
) -> Result<BatchOutcome, AliasGcFailure> {
    let mut deleted_messages = 0usize;
    let mut processed = 0usize;
    let mut skipped_locked = 0usize;
    for message_key in candidates {
        if Instant::now() >= budget.deadline {
            return Ok(BatchOutcome {
                deleted_messages,
                processed,
                skipped_locked,
                deadline_reached: true,
            });
        }
        // GC is an epoch-aware writer; the entry module's unattested begin
        // installs the proof.
        let mut tx = open_unattested_gc_writer(db, budget.lock_timeout, budget.statement_timeout)
            .await
            .map_err(|error| gc_failure(deleted_messages, gc_entry_error(error)))?
            .prove_epoch()
            .await
            .map_err(|error| gc_failure(deleted_messages, gc_entry_error(error)))?;
        match lock_eligible_terminal_message(&mut tx, message_key, cutoff)
            .await
            .map_err(|error| gc_failure(deleted_messages, error))?
        {
            CandidateLock::Eligible => {}
            CandidateLock::Skipped(reason) => {
                if reason == SkipReason::LockedElsewhere {
                    skipped_locked += 1;
                }
                tx.commit()
                    .await
                    .map_err(|error| gc_database_failure(deleted_messages, error))?;
                continue;
            }
        }
        // Inspect the immutable mapping only after locking the source. A stale
        // candidate that has become a child must never be reclaimed alone.
        let pair = rejection_pair(&mut tx, message_key)
            .await
            .map_err(|error| gc_failure(deleted_messages, error))?;
        let child = match pair {
            RejectionPair::Retained => {
                tx.commit()
                    .await
                    .map_err(|error| gc_database_failure(deleted_messages, error))?;
                continue;
            }
            RejectionPair::Standalone => None,
            RejectionPair::Source(child) => {
                match lock_eligible_terminal_message(&mut tx, child, cutoff)
                    .await
                    .map_err(|error| gc_failure(deleted_messages, error))?
                {
                    CandidateLock::Eligible => Some(child),
                    CandidateLock::Skipped(reason) => {
                        if reason == SkipReason::LockedElsewhere {
                            skipped_locked += 1;
                        }
                        tx.commit()
                            .await
                            .map_err(|error| gc_database_failure(deleted_messages, error))?;
                        continue;
                    }
                }
            }
        };
        // No chain is reclaimed as a pair. Mapping insertion takes the source
        // lock, so these reads remain stable until the transaction completes.
        let standalone_blocked = child.is_none()
            && owner_result_retains_source(&mut tx, message_key)
                .await
                .map_err(|error| gc_database_failure(deleted_messages, error))?;
        let child_blocked = if let Some(child) = child {
            owner_result_retains_source(&mut tx, child)
                .await
                .map_err(|error| gc_database_failure(deleted_messages, error))?
        } else {
            false
        };
        if standalone_blocked || child_blocked {
            tx.commit()
                .await
                .map_err(|error| gc_database_failure(deleted_messages, error))?;
            continue;
        }
        let members = [Some(message_key), child];
        let mut ready = true;
        for member in members.into_iter().flatten() {
            // Recompute custody and both retention clocks while both canonical
            // locks are held. NULL clocks are adopted for a full new tail.
            refresh_retention(&mut tx, member, now)
                .await
                .map_err(|error| gc_failure(deleted_messages, error.into()))?;
            let complete =
                crate::ingress_uow::EffectReceiptRepository::receipts_complete_on_transaction(
                    &mut tx, member,
                )
                .await
                .map_err(|error| gc_failure(deleted_messages, error.into()))?;
            let expired = gc_message_expired(&mut tx, member, cutoff)
                .await
                .map_err(|error| gc_database_failure(deleted_messages, error))?;
            ready &= complete && expired;
        }
        if !ready {
            tx.commit()
                .await
                .map_err(|error| gc_database_failure(deleted_messages, error))?;
            processed += 1;
            continue;
        }
        // The mapping cascades only inside this transaction. Delete the child
        // first, then its source, or roll back every change to both rows.
        let mut deleted = 0u64;
        let mut lost_eligibility = false;
        for member in [child, Some(message_key)].into_iter().flatten() {
            let count = delete_gc_message(&mut tx, member)
                .await
                .map_err(|error| gc_database_failure(deleted_messages, error))?;
            if count != 1 {
                lost_eligibility = true;
                break;
            }
            deleted += count;
        }
        if lost_eligibility {
            tx.rollback()
                .await
                .map_err(|error| gc_database_failure(deleted_messages, error))?;
            continue;
        }
        tx.commit()
            .await
            .map_err(|error| gc_database_failure(deleted_messages, error))?;
        let deleted = usize::try_from(deleted).map_err(|_| {
            gc_failure(
                deleted_messages,
                IngressSubstrateError::Database {
                    retry_class: DbRetryClass::NotRetryable,
                    cause: None,
                }
                .into(),
            )
        })?;
        budget.progress.record(deleted);
        deleted_messages += deleted;
        processed += 1;
    }

    Ok(BatchOutcome {
        deleted_messages,
        processed,
        skipped_locked,
        deadline_reached: false,
    })
}
