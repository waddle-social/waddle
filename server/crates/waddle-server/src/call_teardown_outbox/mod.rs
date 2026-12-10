//! Durable retry queue for call teardown side effects.
//!
//! The outbox stores typed teardown intent before the server-specific drain
//! decides whether this node owns the relevant clustered scope and executes
//! the effect. Raw 1:1 call IDs have no room JID and are fenced to the exact
//! process incarnation that produced them because their live registries are
//! node-local.

mod drain;
mod producer;
mod schema;
mod store;
mod store_jobs;
mod store_rows;
mod types;

#[cfg(test)]
pub(crate) use drain::drain_due;
#[cfg(feature = "test-support")]
pub(crate) use drain::drain_store_at;
pub(crate) use drain::{drain_due_from, drain_terminal_muji_for_call};
pub(crate) use producer::{
    enqueue_batch_for_call, enqueue_for_call, teardown_failure_sink,
    CallTeardownPersistenceSupervisor,
};

pub use store::{
    retry_delay_ms, CallTeardownOutboxStore, BASE_RETRY_DELAY_MS, CLAIM_TIMEOUT_MS,
    FAILED_RETENTION_MS, MAX_ATTEMPTS, MAX_RETRY_DELAY_MS,
};
pub use types::CallTeardownOutboxError;
pub use types::{
    AuthorizationRecheckCause, CallTeardownIntent, CallTeardownIntentId, CallTeardownJob,
    CallTeardownLastError, CallTeardownProducingNode, CallTeardownQueueStats,
    CallTeardownRetryOutcome, CallTeardownRetryReason, CallTeardownStatus, ClaimToken,
    RetirementCause, TeardownTarget,
};

#[cfg(test)]
mod tests;
