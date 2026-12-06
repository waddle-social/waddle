//! Protocol epoch prelock, error sanitization, and local transaction timeouts
//! for ingress-guarded writers.

use std::time::Duration as StdDuration;

use thiserror::Error;
use waddle_xmpp::ingress::ProtocolEpoch;

use crate::ingress_retry::{is_database_timeout, DatabaseCause, DbRetryClass};
use crate::typed_entry::PreparedAttestedReceiptWriter;
use crate::{DatabaseDriver, DatabaseError, Transaction};

const READ_EPOCH_SQLITE: &str = r#"SELECT epoch FROM ingress_protocol_epoch WHERE id = 1 "#;

/// Highest protocol epoch whose write semantics this binary implements.
///
/// Epoch 1 requires the transaction-local proof on every guarded write.
/// Epoch 2 additionally carries remote room acceptance through the durable
/// mailbox (see [`mailbox_acceptance_epoch`]). A binary that implements only
/// epoch 1 refuses a live epoch 2 inside its own transaction, so it cannot
/// commit a relay-era dispatch beside mailbox-era ones.
///
/// The GC's self-installed proof claims at most this epoch; a live epoch
/// beyond it fails closed so a future activation fences old collectors
/// instead of being claimed automatically. Bump only in the slice that
/// teaches the substrate the new epoch's semantics.
pub fn supported_protocol_epoch() -> ProtocolEpoch {
    ProtocolEpoch::from_storage(2)
}

/// The protocol epoch from which a clustered PostgreSQL deployment carries
/// remote room acceptance through the durable mailbox and seals clustered
/// room manifests.
///
/// Every ingress transaction reads the live epoch under its row lock, so the
/// epoch is the cutover boundary: a commit at an earlier epoch dispatches to
/// the room owner through the ordered relay and writes no mailbox entry, and
/// a commit at this epoch or later appends one. The owner phase activates
/// the epoch while no server runs; the two kinds of commit never interleave.
pub fn mailbox_acceptance_epoch() -> ProtocolEpoch {
    ProtocolEpoch::from_storage(2)
}

/// Fail-closed errors for the dark ingress substrate.
///
/// The database adapter error itself is intentionally not retained as a
/// source: raw diagnostics could include SQL values, while an origin-id is an
/// opaque client value that must never appear in Debug or Display output.
/// Only the bounded [`DatabaseCause`](crate::ingress_retry::DatabaseCause)
/// (error kind and engine message) is kept.
#[derive(Debug, Error)]
pub enum IngressSubstrateError {
    #[error("ingress storage transaction timed out")]
    Timeout,
    #[error("malformed stored envelope")]
    InvalidStoredEnvelope,
    #[error("message key is already bound to a different digest or envelope")]
    MessageContentConflict,
    #[error("malformed stored stream binding or checkpoint")]
    InvalidStoredStream,
    #[error("ingress stream is missing")]
    StreamMissing,
    #[error("ingress substrate database operation failed")]
    Database {
        retry_class: DbRetryClass,
        /// Engine diagnostic, absent where the failure was synthesized.
        #[source]
        cause: Option<DatabaseCause>,
    },
    #[error("ingress substrate returned a malformed stored message key")]
    InvalidStoredMessageKey,
    #[error("ingress substrate returned a malformed stored timestamp")]
    InvalidStoredTimestamp,
    #[error("ingress substrate returned a malformed semantic digest")]
    InvalidStoredDigest,
    #[error("persisted ingress alias identity is malformed or inconsistent with its hash")]
    AliasIdentityConflict,
    #[error("relayed origin alias does not prove the supplied canonical message")]
    RelayedAliasUnproven,
    #[error("canonical source principal conflicts with its immutable source binding")]
    SourceBindingConflict,
    #[error("canonical source principal is not durably asserted")]
    PrincipalAssertionFailed,
    #[error("ingress alias disappeared during concurrent resolution")]
    AliasMissingAfterConflict,
    #[error("ingress definer API returned an invalid result")]
    InvalidDefinerApiResult,
    #[error("ingress sm ordinal is already bound to a different message")]
    SmOrdinalConflict,
    #[error("ingress delivery key is already bound to a different message")]
    DeliveryKeyConflict,
    #[error("live ingress protocol epoch exceeds what this binary supports")]
    UnsupportedLiveEpoch,
    #[error("ingress schema identity changed before the epoch prelock")]
    SchemaIdentityMismatch,
    #[error("ingress epoch changed while preparing the V1009 compatibility lock")]
    EpochChangedDuringPreparation,
    #[error("the ingress relation prelock requires READ COMMITTED isolation")]
    ReadCommittedRequired,
    #[error("the pooled receipt COMMIT outcome is indeterminate")]
    ReceiptCommitIndeterminate,
}

/// Sanitize a database driver error before surfacing it from the ingress
/// boundary.
pub fn discard_database_error(error: DatabaseError) -> IngressSubstrateError {
    if is_database_timeout(&error) {
        return IngressSubstrateError::Timeout;
    }
    IngressSubstrateError::Database {
        retry_class: DbRetryClass::from_database_error(&error),
        cause: Some(DatabaseCause::from_database_error(&error)),
    }
}

/// Why the singleton epoch row could not be read `FOR SHARE`. Kept as the
/// raw driver error so callers can classify Postgres timeouts before
/// discarding the diagnostic.
pub enum EpochLockError {
    Database(DatabaseError),
    MissingRow,
    UnsupportedLiveEpoch,
}

/// Acquire the singleton epoch row `FOR SHARE` as the first lock of a
/// substrate write transaction.
///
/// Global lock order: **epoch row, then message row, then child rows**.
pub async fn acquire_epoch_lock_first(
    tx: &mut Transaction<'_>,
) -> Result<ProtocolEpoch, IngressSubstrateError> {
    acquire_epoch_lock_first_in_prepared_transaction(tx, None).await
}

async fn acquire_epoch_lock_first_in_prepared_transaction(
    tx: &mut Transaction<'_>,
    prepared: Option<&PreparedAttestedReceiptWriter>,
) -> Result<ProtocolEpoch, IngressSubstrateError> {
    read_live_epoch_for_share_in_prepared_transaction(tx, prepared)
        .await
        .map_err(|error| match error {
            EpochLockError::Database(error) => discard_database_error(error),
            EpochLockError::MissingRow => IngressSubstrateError::Database {
                retry_class: DbRetryClass::NotRetryable,
                cause: None,
            },
            EpochLockError::UnsupportedLiveEpoch => IngressSubstrateError::UnsupportedLiveEpoch,
        })
}

pub async fn acquire_supported_epoch_lock_first(
    tx: &mut Transaction<'_>,
) -> Result<ProtocolEpoch, IngressSubstrateError> {
    acquire_supported_epoch_in_prepared_transaction(tx, None).await
}

pub async fn acquire_supported_epoch_in_prepared_transaction(
    tx: &mut Transaction<'_>,
    prepared: Option<&PreparedAttestedReceiptWriter>,
) -> Result<ProtocolEpoch, IngressSubstrateError> {
    let live = acquire_epoch_lock_first_in_prepared_transaction(tx, prepared).await?;
    if live > supported_protocol_epoch() {
        return Err(IngressSubstrateError::UnsupportedLiveEpoch);
    }
    Ok(live)
}

pub async fn read_live_epoch_for_share(
    tx: &mut Transaction<'_>,
) -> Result<ProtocolEpoch, EpochLockError> {
    read_live_epoch_for_share_in_prepared_transaction(tx, None).await
}

async fn read_live_epoch_for_share_in_prepared_transaction(
    tx: &mut Transaction<'_>,
    _prepared: Option<&PreparedAttestedReceiptWriter>,
) -> Result<ProtocolEpoch, EpochLockError> {
    let mut rows = tx
        .query(READ_EPOCH_SQLITE, ())
        .await
        .map_err(EpochLockError::Database)?;
    let live_epoch: i64 = rows
        .next()
        .await
        .map_err(EpochLockError::Database)?
        .ok_or(EpochLockError::MissingRow)?
        .get(0)
        .map_err(EpochLockError::Database)?;
    u32::try_from(live_epoch)
        .map(ProtocolEpoch::from_storage)
        .map_err(|_| EpochLockError::UnsupportedLiveEpoch)
}

/// Install transaction-local PostgreSQL `lock_timeout` / `statement_timeout`
/// bounds (`SET LOCAL` semantics: they revert at commit or rollback).
/// Returns whether the driver confirmed the settings; `false` is a
/// defensive signal for a missing `set_config` row.
pub async fn set_local_transaction_timeouts(
    tx: &mut Transaction<'_>,
    lock_timeout: StdDuration,
    statement_timeout: StdDuration,
) -> Result<bool, DatabaseError> {
    if tx.driver() == DatabaseDriver::Sqlite {
        return Ok(true);
    }
    let mut proof = tx
        .query(
            r#"
            SELECT
                set_config('lock_timeout', ?, true),
                set_config('statement_timeout', ?, true)
            "#,
            crate::db_params![
                format!("{}ms", lock_timeout.as_millis()),
                format!("{}ms", statement_timeout.as_millis()),
            ],
        )
        .await?;
    Ok(proof.next().await?.is_some())
}

/// Bound raw writer waits without relaxing a tighter transaction setting.
pub async fn tighten_local_transaction_timeouts(
    tx: &mut Transaction<'_>,
) -> Result<bool, DatabaseError> {
    if tx.driver() == DatabaseDriver::Sqlite {
        return Ok(true);
    }
    let mut rows = tx
        .query(
            r#"
            SELECT
              set_config('lock_timeout', CASE
                WHEN current_setting('lock_timeout')::interval = interval '0 ms'
                  OR current_setting('lock_timeout')::interval > interval '100 ms'
                THEN '100ms' ELSE current_setting('lock_timeout') END, true),
              set_config('statement_timeout', CASE
                WHEN current_setting('statement_timeout')::interval = interval '0 ms'
                  OR current_setting('statement_timeout')::interval > interval '250 ms'
                THEN '250ms' ELSE current_setting('statement_timeout') END, true)
            "#,
            (),
        )
        .await?;
    Ok(rows.next().await?.is_some())
}
