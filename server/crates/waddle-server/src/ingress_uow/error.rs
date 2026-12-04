use crate::inbox::InboxTxError;
use crate::server::routes::interpret::effects::PlanFailure;
use thiserror::Error;
use waddle_xmpp::ingress::ProtocolEpoch;

use crate::db::DatabaseError;
use crate::ingress_substrate::IngressSubstrateError;
use crate::ingress_uow::DbRetryClass;
use waddle_xmpp::ingress::EffectIntentCodecError;

impl IngressUowError {
    pub fn retry_class(&self) -> DbRetryClass {
        match self {
            Self::Database { retry_class, .. } => *retry_class,
            Self::RoomObservation(super::ObservationError::RetryableDatabase(retry_class)) => {
                *retry_class
            }
            Self::Substrate(IngressSubstrateError::Database { retry_class, .. }) => *retry_class,
            Self::MamStore(waddle_xmpp::mam::MamTxStoreError::Database(error)) => {
                if let Some(error) = error.downcast_ref::<DatabaseError>() {
                    DbRetryClass::from_database_error(error)
                } else if let Some(error) = error.downcast_ref::<sqlx::Error>() {
                    DbRetryClass::from_sqlx_error(error)
                } else {
                    DbRetryClass::NotRetryable
                }
            }
            Self::Inbox(crate::inbox::InboxTxError::Database(error)) => {
                DbRetryClass::from_database_error(error)
            }
            _ => DbRetryClass::NotRetryable,
        }
    }
}

impl From<waddle_xmpp::mam::MamTxStoreError> for IngressUowError {
    /// A lock or statement timeout inside the archive writer (for example a
    /// contended per-archive ordinal counter) is the same bounded Phase B
    /// wait as any other; it surfaces as `Timeout`, never as a storage fault.
    fn from(error: waddle_xmpp::mam::MamTxStoreError) -> Self {
        if let waddle_xmpp::mam::MamTxStoreError::Database(source) = &error {
            let timed_out = match source.downcast_ref::<DatabaseError>() {
                Some(error) => super::retry::is_database_timeout(error),
                None => matches!(
                    source.downcast_ref::<sqlx::Error>(),
                    Some(sqlx::Error::Database(database))
                        if matches!(database.code().as_deref(), Some("57014" | "55P03"))
                ),
            };
            if timed_out {
                return Self::Timeout;
            }
        }
        Self::MamStore(error)
    }
}

impl From<DatabaseError> for IngressUowError {
    fn from(error: DatabaseError) -> Self {
        if super::retry::is_database_timeout(&error) {
            return Self::Timeout;
        }
        Self::Database {
            retry_class: DbRetryClass::from_database_error(&error),
            cause: Some(super::DatabaseCause::from_database_error(&error)),
        }
    }
}

impl From<crate::ingress_substrate::IngressEntryError> for IngressUowError {
    /// The typed ingress entry reports its refusals unconverted; database
    /// and substrate failures take the same classification here as when a
    /// unit-of-work statement fails directly.
    fn from(error: crate::ingress_substrate::IngressEntryError) -> Self {
        use crate::ingress_substrate::IngressEntryError;
        match error {
            IngressEntryError::AcquisitionTimeout => Self::Timeout,
            IngressEntryError::Database(error) => error.into(),
            IngressEntryError::BoundsUnproven => Self::TransactionBoundsUnproven,
            IngressEntryError::Preparation(error) => error.into(),
            IngressEntryError::EpochUnsupported { live, supported } => {
                Self::EpochUnsupported { live, supported }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn observer_parent_contention_retries_the_whole_transaction() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = AtomicUsize::new(0);
        let result = crate::ingress_uow::run_with_retry(2, || async {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(IngressUowError::from(
                    super::super::ObservationError::RetryableDatabase(
                        DbRetryClass::CanonicalLockContention,
                    ),
                ))
            } else {
                Ok(())
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "sanitized observation contention must retain its retry class"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
}

/// Fail-closed errors from the ingress unit of work.
#[derive(Debug, Error)]
pub enum IngressUowError {
    #[error("carbon fanout has unresolved resource sends")]
    UnresolvedCarbonSend,
    #[error("send lease duration must be positive and representable")]
    InvalidSendLeaseDuration,
    #[error("stored send attempt state is malformed")]
    InvalidStoredSendAttempt,
    #[error(transparent)]
    Plan(#[from] PlanFailure),
    #[error("planned room delivery is missing its authoritative stanza-id")]
    MissingRoomStanzaId,
    #[error("stored effect receipt identity is malformed")]
    InvalidStoredReceiptHash,
    #[error("recipient blocklist is unavailable during ingress recovery")]
    BlocklistUnavailable(#[source] waddle_xmpp::xep::xep0191::BlockingStorageError),
    #[error("ingress transaction timed out before commit")]
    Timeout,
    #[error("the occupant-id secret is not bound to this ingress authority")]
    OccupantIdSecretUnbound,
    #[error("ingress authority has stopped")]
    AuthorityStopped,
    #[error("authenticated principal is no longer asserted")]
    PrincipalAssertionFailed,
    #[error("extension grant assertion failed: {0}")]
    ExtensionGrantAssertionFailed(super::GrantAssertionFailure),
    #[error("stored extension grant is malformed")]
    InvalidStoredExtensionGrant,
    #[error("extension ingress does not support remote-owned rooms")]
    ExtensionRemoteRoomUnsupported,
    #[error("room snapshot generation is stale")]
    RoomGenerationStale,
    #[error(
        "an admitted room acceptance sealed no manifest, or its manifest holds work outside \
         the audience the host-grant authority admitted"
    )]
    HostGrantAudienceUnproven,
    #[error("ingress frontier is stale")]
    IngressFrontierStale,
    #[error("commit acknowledgement was lost")]
    AmbiguousCommit,
    #[error("ingress transaction timeout bounds were not proven before taking locks")]
    TransactionBoundsUnproven,
    #[error("ingress inbox projection mutation does not apply to this durable effect")]
    UnsupportedInboxProjection,
    #[error("ingress tombstone payload could not be encoded")]
    TombstonePayloadEncoding,
    #[error("stored archive rich payload could not be decoded")]
    InvalidArchiveRichPayload,

    #[error("this operation requires single-node ingress fencing")]
    SingleNodeFencingRequired,
    #[error("this repository operation requires PostgreSQL")]
    PostgresRequired,
    #[error("ingress writer requires a physically attested PostgreSQL pool")]
    AttestedPoolRequired,
    #[error("live ingress protocol epoch exceeds what this binary supports")]
    EpochUnsupported {
        live: ProtocolEpoch,
        supported: ProtocolEpoch,
    },
    #[error("ingress epoch proof query returned no row")]
    EpochProofMissing,
    #[error("ingress unit of work lineage attestation failed")]
    Lineage(#[source] DatabaseError),
    #[error("ingress unit of work database operation failed")]
    Database {
        retry_class: DbRetryClass,
        /// Engine diagnostic, absent where the failure was synthesized.
        #[source]
        cause: Option<super::DatabaseCause>,
    },
    #[error(transparent)]
    MamStore(waddle_xmpp::mam::MamTxStoreError),
    #[error(transparent)]
    Inbox(#[from] InboxTxError),
    #[error(transparent)]
    RoomObservation(#[from] super::ObservationError),
    #[error(transparent)]
    Substrate(#[from] IngressSubstrateError),
    #[error("ingress effect-intent encoding failed")]
    EffectIntentCodec(#[from] EffectIntentCodecError),
    #[error("ingress effect-intent conflicts with an existing immutable row")]
    EffectIntentConflict,
    #[error("recorded archive ordinal {recorded:?} conflicts with {stored:?}")]
    ArchiveOrdinalConflict {
        recorded: waddle_xmpp::mam::ArchiveOrdinal,
        stored: waddle_xmpp::mam::ArchiveOrdinal,
    },
    #[error("ingress effect-intent message row is missing")]
    EffectIntentMessageMissing,
    #[error("ingress effect-intent ordinal cannot be represented")]
    EffectIntentOrdinalOverflow,
    #[error("stored ingress stream identity is malformed")]
    InvalidStoredSmIngressId,
    #[error("stored carbon receipt recipient is malformed")]
    InvalidStoredCarbonRecipient,
    #[error("stored delivery progress resource is malformed")]
    InvalidStoredDeliveryResource,
    #[error("stored canonical message timestamp is malformed")]
    InvalidStoredMessageTimestamp,
    #[error("stored ingress frontier is malformed")]
    InvalidStoredFrontier,
    #[error("ingress stream is missing")]
    SmIngressStreamMissing,
    #[error("authenticated principal reference cannot be represented in storage")]
    PrincipalReferenceOutOfRange,
    #[error("stored principal expiry is malformed")]
    InvalidStoredPrincipalExpiry,
    #[error("the exact ownership claim is not held")]
    ClaimFenceMissing,
    #[error(transparent)]
    Mailbox(#[from] super::MailboxError),
    #[error(transparent)]
    RoomRequest(#[from] super::RoomRequestError),
}

/// `error` and each of its sources, outermost first, joined with `: `, for a
/// log field that must not hide the root cause behind a wrapper's message.
pub(crate) fn display_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
